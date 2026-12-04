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
pub fn link_any(target: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dst)
}

/// Link `dst` -> `target` (see the Unix variant): symlink, else junction / copy.
#[cfg(windows)]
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

/// Create the NTFS junction `dst` -> `target` (an absolute directory) with `mklink /J`, which
/// needs no privilege. The paths are quoted for `cmd.exe`; `%` and `"` cannot be quoted, so a
/// path holding either is refused instead of being mangled.
#[cfg(windows)]
pub fn junction(target: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};
    let (t, d) = (target.display().to_string(), dst.display().to_string());
    if t.contains(['%', '"']) || d.contains(['%', '"']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("junction {d}: `%` or `\"` in the path cannot be passed to mklink"),
        ));
    }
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

#[cfg(all(test, unix))]
mod tests {
    use super::link_any;
    use std::fs;

    #[test]
    fn links_a_directory_that_reads_through() {
        let root = std::env::temp_dir().join(format!("sace-host-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("deps/pkg")).unwrap();
        fs::write(root.join("deps/pkg/index.js"), "x").unwrap();
        link_any(&root.join("deps"), &root.join("node_modules")).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("node_modules/pkg/index.js")).unwrap(),
            "x"
        );
        assert!(
            fs::symlink_metadata(root.join("node_modules"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
