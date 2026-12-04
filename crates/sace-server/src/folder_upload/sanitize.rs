//! Path and session-token validation shared by the streaming upload API (#177).

use std::path::PathBuf;

use super::types::UploadError;

pub(crate) fn validate_rel_path(raw: &str) -> Result<PathBuf, UploadError> {
    if raw.is_empty() || raw.len() > 512 || raw.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(UploadError::InvalidPath(raw.to_owned()));
    }

    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(UploadError::InvalidPath(raw.to_owned()));
    }

    let mut path = PathBuf::new();
    for component in normalized
        .split('/')
        .filter(|component| !component.is_empty())
    {
        if component == "."
            || component == ".."
            || component.eq_ignore_ascii_case(".git")
            || component.contains(':')
            || component.ends_with(['.', ' '])
        {
            return Err(UploadError::InvalidPath(raw.to_owned()));
        }
        path.push(component);
    }
    Ok(path)
}

/// Accept only `[A-Za-z0-9_-]{8,64}` chunked-session tokens, so an `upload_id` can never add
/// path separators, `.` / `..` components or other traversal to a staging directory name.
pub(crate) fn validate_upload_id(raw: &str) -> Result<(), UploadError> {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
    if (8..=64).contains(&raw.len()) && raw.bytes().all(allowed) {
        return Ok(());
    }
    Err(UploadError::InvalidUploadId(raw.chars().take(80).collect()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{UploadError, validate_rel_path, validate_upload_id};

    #[test]
    fn accepts_well_formed_upload_ids() {
        let longest = "a".repeat(64);
        for id in ["abcdEFGH", "0123456789abcdef_-", longest.as_str()] {
            assert_eq!(validate_upload_id(id), Ok(()), "{id}");
        }
    }

    #[test]
    fn rejects_traversal_and_malformed_upload_ids() {
        let too_long = "a".repeat(65);
        for id in [
            "",
            "short",
            too_long.as_str(),
            "../../etc/passwd",
            "..%2f..%2fetc",
            "abcd/efgh",
            "abcd\\efgh",
            "abcdefgh.",
            "abcd efgh",
            "abcdefg\0h",
            "abcdéfgh",
        ] {
            assert!(
                matches!(validate_upload_id(id), Err(UploadError::InvalidUploadId(_))),
                "{id:?}"
            );
        }
    }

    #[test]
    fn rejects_parent_traversal() {
        for path in ["../etc/passwd", "foo/../bar", "foo\\..\\bar"] {
            assert!(validate_rel_path(path).is_err(), "{path}");
        }
    }

    #[test]
    fn rejects_absolute_paths() {
        for path in ["/abs/path", "\\abs\\path", "\\\\host\\share"] {
            assert!(validate_rel_path(path).is_err(), "{path}");
        }
    }

    #[test]
    fn rejects_windows_drive_and_stream_paths() {
        for path in ["C:\\foo", "z:foo", "dir/C:foo", "file:stream"] {
            assert!(validate_rel_path(path).is_err(), "{path}");
        }
    }

    #[test]
    fn rejects_current_directory_components() {
        assert!(validate_rel_path("./file").is_err());
        assert!(validate_rel_path("dir/./file").is_err());
    }

    #[test]
    fn rejects_git_metadata() {
        for path in [".git/config", "folder/.GiT/config", ".git./config"] {
            assert!(validate_rel_path(path).is_err(), "{path}");
        }
    }

    #[test]
    fn rejects_ascii_control_characters() {
        for path in ["foo/\0bar", "foo/\x1fbar", "foo/\x7fbar"] {
            assert!(validate_rel_path(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn rejects_empty_path() {
        assert!(validate_rel_path("").is_err());
    }

    #[test]
    fn limits_path_length_in_bytes() {
        let component = "é".repeat(128);
        let path = format!("{}/{}", "a".repeat(255), component);
        assert!(validate_rel_path(&path).is_ok());
        assert!(validate_rel_path(&format!("{path}x")).is_err());
    }

    #[test]
    fn normalizes_separators_and_empty_components() {
        assert_eq!(
            validate_rel_path("src\\nested//file.bin"),
            Ok(PathBuf::from("src").join("nested").join("file.bin"))
        );
        assert_eq!(
            validate_rel_path("bad/../x"),
            Err(UploadError::InvalidPath("bad/../x".to_owned()))
        );
    }
}
