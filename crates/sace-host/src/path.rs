//! Paths handed to child processes.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// `path` without the verbatim `\\?\` prefix `fs::canonicalize` adds on Windows, when the rest
/// is an ordinary drive path. `cmd.exe`, which runs every `.cmd` / `.bat` shim, refuses a
/// verbatim working directory and silently falls back to `C:\Windows`. Other paths, and every
/// path off Windows, are returned unchanged.
pub fn plain_path(path: &Path) -> PathBuf {
    if cfg!(windows)
        && let Some(rest) = path.to_str().and_then(strip_verbatim_drive)
    {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// `C:\x` for `\\?\C:\x`; `None` for anything else (no prefix, `\\?\UNC\...`, devices).
pub fn strip_verbatim_drive(s: &str) -> Option<&str> {
    let rest = s.strip_prefix(r"\\?\")?;
    let b = rest.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\').then_some(rest)
}

/// `fs::canonicalize(path)` as a [`plain_path`]: safe as a child's working directory or argument.
pub fn canonical_plain(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(|p| plain_path(&p))
}

/// The user's home directory: a non-empty `HOME`, else a non-empty `USERPROFILE` (Windows sets
/// only the latter).
pub fn home_dir() -> Option<PathBuf> {
    home_dir_from(std::env::var_os("HOME"), std::env::var_os("USERPROFILE"))
}

/// [`home_dir`] over explicit `HOME` / `USERPROFILE` values.
pub fn home_dir_from(home: Option<OsString>, userprofile: Option<OsString>) -> Option<PathBuf> {
    home.filter(|v| !v.is_empty())
        .or_else(|| userprofile.filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::{home_dir_from, plain_path, strip_verbatim_drive};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    #[test]
    fn verbatim_drive_paths_are_recognised_and_others_are_not() {
        assert_eq!(strip_verbatim_drive(r"\\?\C:\Users\x"), Some(r"C:\Users\x"));
        assert_eq!(strip_verbatim_drive(r"\\?\d:\repo"), Some(r"d:\repo"));
        assert_eq!(strip_verbatim_drive(r"\\?\UNC\srv\share"), None);
        assert_eq!(strip_verbatim_drive(r"\\?\C:"), None);
        assert_eq!(strip_verbatim_drive(r"C:\Users\x"), None);
        assert_eq!(strip_verbatim_drive("/tmp/x"), None);
    }

    #[test]
    fn plain_path_strips_only_on_windows() {
        let verbatim = Path::new(r"\\?\D:\repo");
        let expected = if cfg!(windows) {
            PathBuf::from(r"D:\repo")
        } else {
            verbatim.to_path_buf()
        };
        assert_eq!(plain_path(verbatim), expected);
        assert_eq!(
            plain_path(Path::new("/srv/repo")),
            PathBuf::from("/srv/repo")
        );
    }

    #[test]
    fn home_prefers_home_then_userprofile_and_skips_empty_values() {
        let s = |v: &str| Some(OsString::from(v));
        assert_eq!(
            home_dir_from(s("/h"), s("C:\\u")),
            Some(PathBuf::from("/h"))
        );
        assert_eq!(
            home_dir_from(s(""), s("C:\\u")),
            Some(PathBuf::from("C:\\u"))
        );
        assert_eq!(
            home_dir_from(None, s("C:\\u")),
            Some(PathBuf::from("C:\\u"))
        );
        assert_eq!(home_dir_from(None, s("")), None);
        assert_eq!(home_dir_from(None, None), None);
    }
}
