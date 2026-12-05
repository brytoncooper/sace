//! Links that work without symlink privilege.

use std::io;
use std::path::Path;

/// Link `dst` -> `target`.
///
/// Unix: a symlink. Windows: a directory or file symlink when this process may create one
/// (Developer Mode or an elevated token), else (os error 1314) an NTFS junction for a directory
/// (no privilege needed) and a copy for a file. A dangling target is skipped there: there is
/// nothing to reach through it. Removing the link deletes only the junction or symlink itself,
/// never what it points at.
#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "sace-host is the single sanctioned wrapper around std::os::unix::fs::symlink (#135)"
)]
pub fn link_any(target: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dst)
}

/// Link `dst` -> `target` (see the Unix variant): symlink, else junction / copy.
#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "sace-host is the single sanctioned wrapper around std::os::windows::fs::symlink_{dir,file} (#135)"
)]
pub fn link_any(target: &Path, dst: &Path) -> io::Result<()> {
    use std::fs;
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let resolved = match dst.parent() {
        Some(parent) if target.is_relative() => parent.join(target),
        _ => target.to_path_buf(),
    };
    match fs::metadata(&resolved) {
        Ok(meta) if meta.is_dir() => {
            if symlink_dir(target, dst).is_ok() {
                return Ok(());
            }
            junction(&crate::plain_path(&resolved), dst)
        }
        Ok(_) => {
            if symlink_file(target, dst).is_ok() {
                return Ok(());
            }
            fs::copy(&resolved, dst).map(drop)
        }
        Err(_) => Ok(()),
    }
}

/// Validate that a path can be quoted safely for `cmd.exe`'s `mklink /J`.
///
/// `%` triggers environment expansion and `"` breaks argument quoting, so either is refused.
#[cfg(any(windows, test))]
fn validate_junction_path(path: &Path, dst: &Path) -> io::Result<String> {
    let text = path.display().to_string();
    if text.contains(['%', '"']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "junction {}: `%` or `\"` in the path cannot be passed to mklink",
                dst.display()
            ),
        ));
    }
    Ok(text)
}

/// Create the NTFS junction `dst` -> `target` (an absolute directory) with `mklink /J`, which
/// needs no privilege. The paths are quoted for `cmd.exe`; `%` and `"` cannot be quoted, so a
/// path holding either is refused instead of being mangled.
#[cfg(windows)]
pub fn junction(target: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    use std::process::Stdio;
    let t = validate_junction_path(target, dst)?;
    let d = validate_junction_path(dst, dst)?;
    let out = crate::command("cmd")
        .raw_arg(format!("/D /C mklink /J \"{d}\" \"{t}\""))
        .stdin(Stdio::null())
        .output()?;
    if out.status.success() && std::fs::symlink_metadata(dst).is_ok() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "junction {d} -> {t} failed: {}{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// Junctions exist only on Windows: elsewhere this always fails with `Unsupported`.
#[cfg(not(windows))]
pub fn junction(target: &Path, dst: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "cannot create junction {} -> {}: NTFS junctions exist only on Windows",
            dst.display(),
            target.display()
        ),
    ))
}

/// No link support on this platform.
#[cfg(not(any(unix, windows)))]
pub fn link_any(target: &Path, dst: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "cannot link {} -> {}: this platform has no symlink support",
            dst.display(),
            target.display()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::{junction, link_any, validate_junction_path};
    use std::fs;
    use std::io;
    use std::path::Path;

    #[test]
    fn junction_path_validation_rejects_cmd_metacharacters() {
        let ok = Path::new(r"C:\Users\dev\repo dir");
        assert_eq!(
            validate_junction_path(ok, ok).unwrap(),
            r"C:\Users\dev\repo dir"
        );
        for bad in [Path::new(r"C:\tmp\%TEMP%\a"), Path::new(r#"C:\tmp\a"b"#)] {
            let err = validate_junction_path(bad, ok).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn junction_is_unsupported_off_windows() {
        let err = junction(Path::new("/tmp/a"), Path::new("/tmp/b")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    #[cfg(unix)]
    #[test]
    fn links_a_directory_and_file_that_read_through() {
        let scratch = crate::ScratchDir::new("link-unix").unwrap();
        let root = scratch.path();
        fs::create_dir_all(root.join("deps/pkg")).unwrap();
        fs::write(root.join("deps/pkg/index.js"), "x").unwrap();
        fs::write(root.join("source.txt"), "hello").unwrap();

        link_any(&root.join("deps"), &root.join("node_modules")).unwrap();
        link_any(&root.join("source.txt"), &root.join("alias.txt")).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("node_modules/pkg/index.js")).unwrap(),
            "x"
        );
        assert_eq!(fs::read_to_string(root.join("alias.txt")).unwrap(), "hello");
        assert!(
            fs::symlink_metadata(root.join("node_modules"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(root.join("alias.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_junction_and_link_any_read_through_and_remove_safely() {
        let scratch = crate::ScratchDir::new("link-win").unwrap();
        let root = scratch.path();
        let deps = root.join("deps");
        fs::create_dir_all(deps.join("pkg")).unwrap();
        fs::write(deps.join("pkg/index.js"), "x").unwrap();
        fs::write(root.join("source.txt"), "hello").unwrap();

        // Direct NTFS junction (works without elevated privileges / Developer Mode).
        let junc = root.join("node_modules_junc");
        junction(&crate::plain_path(&deps), &junc).unwrap();
        assert_eq!(fs::read_to_string(junc.join("pkg/index.js")).unwrap(), "x");
        fs::remove_dir(&junc).unwrap();
        assert!(
            deps.join("pkg/index.js").is_file(),
            "removing a junction must never delete target contents"
        );

        // `link_any` handles both directories (symlink or junction) and files (symlink or copy).
        link_any(&deps, &root.join("node_modules")).unwrap();
        link_any(&root.join("source.txt"), &root.join("alias.txt")).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("node_modules/pkg/index.js")).unwrap(),
            "x"
        );
        assert_eq!(fs::read_to_string(root.join("alias.txt")).unwrap(), "hello");

        // Hostile characters in junction paths are rejected before invoking `cmd.exe`.
        let err = junction(&deps, &root.join("bad%name")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
