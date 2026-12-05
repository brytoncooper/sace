//! Paths handed to child processes.

use std::ffi::OsString;
use std::fmt::Write as _;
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
#[expect(
    clippy::disallowed_methods,
    reason = "sace-host is the single sanctioned wrapper around std::fs::canonicalize (#135)"
)]
pub fn canonical_plain(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(|p| plain_path(&p))
}

/// Reject parent-directory components and NUL before resolving an untrusted host path.
///
/// # Errors
///
/// Returns an invalid-input error if either is present.
pub fn validate_lexical_path(path: &Path) -> io::Result<()> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "must not contain NUL",
        ));
    }
    if path.components().any(|component| {
        matches!(component, std::path::Component::ParentDir)
            || matches!(component, std::path::Component::Normal(part) if part == "..")
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "must not contain `..` components",
        ));
    }
    Ok(())
}

/// RFC 8089 `file:` URI of `path`, percent-encoded.
///
/// On Windows a drive path becomes `file:///C:/...` and a UNC path `file://server/share/...`,
/// after any verbatim `\\?\` prefix is dropped, so LSP servers (`rust-analyzer`, Lean, etc.)
/// match documents by exact URI.
pub fn path_to_uri(path: &Path) -> String {
    path_text_to_uri(&path.to_string_lossy(), cfg!(windows))
}

/// [`path_to_uri`] over the path's text; `windows` selects Windows path syntax.
pub fn path_text_to_uri(text: &str, windows: bool) -> String {
    let mut out = String::from("file://");
    let mut path = text.to_string();
    let mut drive = false;
    if windows {
        let plain = match text.strip_prefix(r"\\?\") {
            Some(rest) => rest
                .strip_prefix(r"UNC\")
                .map_or_else(|| rest.to_string(), |unc| format!(r"\\{unc}")),
            None => text.to_string(),
        };
        path = plain.replace('\\', "/");
        if let Some(unc) = path.strip_prefix("//") {
            // The UNC server is the URI authority: `file://server/share/...`.
            path = unc.to_string();
        } else {
            let b = path.as_bytes();
            drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
            if drive {
                path.insert(0, '/');
            }
        }
    }
    for (i, b) in path.bytes().enumerate() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(char::from(b));
            }
            // The drive colon of `/C:/...` stays literal.
            b':' if drive && i == 2 => out.push(':'),
            _ => _ = write!(out, "%{b:02X}"),
        }
    }
    out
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
    use super::{
        canonical_plain, home_dir_from, path_text_to_uri, path_to_uri, plain_path,
        strip_verbatim_drive,
    };
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};

    #[test]
    fn lexical_path_rejects_parent_components_and_nul() {
        let mut invalid = vec!["workspace/missing/../repo", "workspace/re\0po"];
        if cfg!(windows) {
            invalid.push(r"C:\workspace/missing\../repo");
        }
        for path in invalid {
            let error = super::validate_lexical_path(Path::new(path)).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{path:?}");
        }
        assert!(super::validate_lexical_path(Path::new("workspace/./repo..")).is_ok());
    }

    #[test]
    fn verbatim_drive_paths_are_recognised_and_others_are_not() {
        assert_eq!(strip_verbatim_drive(r"\\?\C:\Users\x"), Some(r"C:\Users\x"));
        assert_eq!(strip_verbatim_drive(r"\\?\d:\repo"), Some(r"d:\repo"));
        assert_eq!(strip_verbatim_drive(r"\\?\UNC\srv\share"), None);
        assert_eq!(strip_verbatim_drive(r"\\?\C:"), None);
        assert_eq!(strip_verbatim_drive(r"\\?\1:\repo"), None);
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
    fn canonical_plain_resolves_links_without_windows_verbatim_prefix() {
        let scratch = crate::ScratchDir::new("canonical-plain").unwrap();
        let target = scratch.path().join("real");
        let link = scratch.path().join("alias");
        fs::create_dir_all(&target).unwrap();
        crate::link_any(&target, &link).unwrap();

        let canonical_target = canonical_plain(&target).unwrap();
        let canonical_link = canonical_plain(&link).unwrap();
        assert_eq!(canonical_link, canonical_target);
        if cfg!(windows) {
            let text = canonical_target.to_string_lossy();
            assert!(
                !text.starts_with(r"\\?\"),
                "canonical_plain must strip verbatim prefix on Windows: {text}"
            );
        }
    }

    #[test]
    fn path_to_uri_encodes_unix_and_windows_drive_verbatim_and_unc_paths() {
        assert_eq!(
            path_to_uri(Path::new("/tmp/a b/src/lib.rs")),
            "file:///tmp/a%20b/src/lib.rs"
        );
        let win = |p| path_text_to_uri(p, true);
        assert_eq!(win(r"C:\a b\src\lib.rs"), "file:///C:/a%20b/src/lib.rs");
        assert_eq!(win(r"d:\repo\src\main.rs"), "file:///d:/repo/src/main.rs");
        assert_eq!(win(r"\\?\C:\ws\src\lib.rs"), "file:///C:/ws/src/lib.rs");
        assert_eq!(win(r"\\server\share\lib.rs"), "file://server/share/lib.rs");
        assert_eq!(
            win(r"\\?\UNC\server\share\a b\lib.rs"),
            "file://server/share/a%20b/lib.rs"
        );
        assert_eq!(win("/tmp/x.rs"), "file:///tmp/x.rs");
        // Only the drive colon stays literal; a backslash is a separator on Windows alone.
        assert_eq!(win(r"C:\a:b.rs"), "file:///C:/a%3Ab.rs");
        assert_eq!(
            path_text_to_uri(r"/tmp/a\b#c%20.rs", false),
            "file:///tmp/a%5Cb%23c%2520.rs"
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
