use super::sanitize::ValidatedFile;
use super::types::UploadError;
use std::path::Path;
use std::process::Command;

pub(crate) fn stage_uploaded_checkout(
    dest_dir: &Path,
    files: &[ValidatedFile],
    init_git: bool,
) -> Result<(), UploadError> {
    let destination_exists = || UploadError::DestinationExists(dest_dir.display().to_string());
    if dest_dir.exists() {
        return Err(destination_exists());
    }
    // Claim the destination atomically so a concurrent upload cannot be removed by cleanup.
    std::fs::create_dir(dest_dir).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            destination_exists()
        } else {
            UploadError::Io(format!("create {}: {err}", dest_dir.display()))
        }
    })?;

    let result = write_uploaded_files(dest_dir, files).and_then(|()| {
        if init_git {
            initialize_git(dest_dir)?;
        }
        Ok(())
    });
    if result.is_err() {
        cleanup_dir(dest_dir);
    }
    result
}

fn write_uploaded_files(dest_dir: &Path, files: &[ValidatedFile]) -> Result<(), UploadError> {
    for file in files {
        let path = dest_dir.join(&file.rel_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| UploadError::Io(format!("create {}: {err}", parent.display())))?;
        }
        std::fs::write(&path, &file.bytes)
            .map_err(|err| UploadError::Io(format!("write {}: {err}", path.display())))?;
    }
    Ok(())
}

fn initialize_git(dest_dir: &Path) -> Result<(), UploadError> {
    if run_git(dest_dir, &["init", "-b", "main", "--template="]).is_err() {
        run_git(dest_dir, &["init", "--template="])?;
    }
    run_git(dest_dir, &["add", "-A"])?;
    run_git(
        dest_dir,
        &[
            "-c",
            "user.name=SACE",
            "-c",
            "user.email=sace@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "Initial import from local folder",
        ],
    )
}

fn run_git(dest_dir: &Path, args: &[&str]) -> Result<(), UploadError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dest_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .map_err(|err| UploadError::GitInit(format!("git {}: {err}", args.join(" "))))?;
    if output.status.success() {
        return Ok(());
    }
    Err(UploadError::GitInit(format!(
        "git {} exited with {}: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn cleanup_dir(dest_dir: &Path) {
    let _ = std::fs::remove_dir_all(dest_dir);
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{UploadError, ValidatedFile, cleanup_dir, stage_uploaded_checkout};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> std::io::Result<Self> {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let parent = std::env::temp_dir();
            loop {
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = parent.join(format!("sace-upload-stage-{}-{id}", std::process::id()));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Ok(Self(path)),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            cleanup_dir(&self.0);
        }
    }

    fn file(path: &str) -> ValidatedFile {
        ValidatedFile {
            rel_path: PathBuf::from(path),
            bytes: b"uploaded content".to_vec(),
        }
    }

    #[test]
    fn stages_checkout_with_git() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        let destination = root.0.join("checkout");
        let files = [file("src/lib.rs"), file("README.md")];

        stage_uploaded_checkout(&destination, &files, true)?;

        for file in &files {
            assert_eq!(std::fs::read(destination.join(&file.rel_path))?, file.bytes);
        }
        assert!(destination.join(".git/HEAD").is_file());
        Ok(())
    }

    #[test]
    fn stages_checkout_without_git() -> Result<(), Box<dyn std::error::Error>> {
        let root = TestDir::new()?;
        let destination = root.0.join("checkout");
        let file = file("src/lib.rs");

        stage_uploaded_checkout(&destination, std::slice::from_ref(&file), false)?;

        assert_eq!(std::fs::read(destination.join(&file.rel_path))?, file.bytes);
        assert!(!destination.join(".git").exists());
        Ok(())
    }

    #[test]
    fn rejects_existing_destination() -> std::io::Result<()> {
        let root = TestDir::new()?;
        let sentinel = root.0.join("existing.txt");
        std::fs::write(&sentinel, b"original")?;

        assert_eq!(
            stage_uploaded_checkout(&root.0, &[file("existing.txt")], false),
            Err(UploadError::DestinationExists(root.0.display().to_string()))
        );
        assert_eq!(std::fs::read(sentinel)?, b"original");
        Ok(())
    }

    #[test]
    fn cleans_up_after_a_write_failure() -> std::io::Result<()> {
        let root = TestDir::new()?;
        let destination = root.0.join("checkout");
        let files = [file("src"), file("src/lib.rs")];

        assert!(matches!(
            stage_uploaded_checkout(&destination, &files, false),
            Err(UploadError::Io(_))
        ));
        assert!(!destination.exists());
        Ok(())
    }
}
