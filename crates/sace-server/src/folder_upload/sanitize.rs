use std::collections::BTreeSet;
use std::path::PathBuf;

use super::types::{
    MAX_UPLOAD_FILE_BYTES, MAX_UPLOAD_FILES, MAX_UPLOAD_TOTAL_BYTES, UploadError, UploadFileEntry,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedFile {
    pub rel_path: PathBuf,
    pub bytes: Vec<u8>,
}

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

pub(crate) fn validate_and_decode_files(
    entries: &[UploadFileEntry],
) -> Result<Vec<ValidatedFile>, UploadError> {
    if entries.is_empty() {
        return Err(UploadError::EmptyUpload);
    }
    if entries.len() > MAX_UPLOAD_FILES {
        return Err(UploadError::TooManyFiles(entries.len()));
    }

    let mut paths = BTreeSet::new();
    let mut files = Vec::with_capacity(entries.len());
    let mut total_bytes = 0;
    for entry in entries {
        let rel_path = validate_rel_path(&entry.path)?;
        if !paths.insert(rel_path.to_string_lossy().to_ascii_lowercase()) {
            return Err(UploadError::DuplicatePath(entry.path.clone()));
        }

        let bytes = decode_base64(&entry.content_base64, &entry.path)?;
        total_bytes += bytes.len();
        if total_bytes > MAX_UPLOAD_TOTAL_BYTES {
            return Err(UploadError::TotalTooLarge(total_bytes));
        }
        files.push(ValidatedFile { rel_path, bytes });
    }
    Ok(files)
}

fn decode_base64(encoded: &str, path: &str) -> Result<Vec<u8>, UploadError> {
    let invalid = || UploadError::InvalidBase64 {
        path: path.to_owned(),
        message: "expected canonical RFC 4648 base64".to_owned(),
    };
    let groups = encoded.as_bytes().chunks_exact(4);
    if !groups.remainder().is_empty() {
        return Err(invalid());
    }

    let padding = usize::from(encoded.ends_with('=')) + usize::from(encoded.ends_with("=="));
    let decoded_len = groups.len() * 3 - padding;
    if decoded_len > MAX_UPLOAD_FILE_BYTES {
        return Err(UploadError::FileTooLarge {
            path: path.to_owned(),
            bytes: decoded_len,
        });
    }

    let group_count = groups.len();
    let mut decoded = Vec::with_capacity(decoded_len);
    for (index, group) in groups.enumerate() {
        let [a, b, c, d] = group else {
            return Err(invalid());
        };
        let last = index + 1 == group_count;
        let a = base64_value(*a).ok_or_else(invalid)?;
        let b = base64_value(*b).ok_or_else(invalid)?;
        decoded.push((a << 2) | (b >> 4));

        if *c == b'=' {
            if !last || *d != b'=' || b & 0x0f != 0 {
                return Err(invalid());
            }
            break;
        }
        let c = base64_value(*c).ok_or_else(invalid)?;
        decoded.push((b << 4) | (c >> 2));
        if *d == b'=' {
            if !last || c & 0x03 != 0 {
                return Err(invalid());
            }
            break;
        }
        let d = base64_value(*d).ok_or_else(invalid)?;
        decoded.push((c << 6) | d);
    }
    Ok(decoded)
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        MAX_UPLOAD_FILE_BYTES, MAX_UPLOAD_FILES, UploadError, UploadFileEntry, ValidatedFile,
        validate_and_decode_files, validate_rel_path, validate_upload_id,
    };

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

    fn entry(path: &str, content: &str) -> UploadFileEntry {
        UploadFileEntry {
            path: path.to_owned(),
            content_base64: content.to_owned(),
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
    fn rejects_empty_upload() {
        assert!(matches!(
            validate_and_decode_files(&[]),
            Err(UploadError::EmptyUpload)
        ));
    }

    #[test]
    fn rejects_too_many_files() {
        let entries: Vec<_> = (0..=MAX_UPLOAD_FILES).map(|_| entry("file", "")).collect();
        assert!(matches!(
            validate_and_decode_files(&entries),
            Err(UploadError::TooManyFiles(count)) if count == MAX_UPLOAD_FILES + 1
        ));
    }

    #[test]
    fn rejects_case_folded_and_normalized_duplicates() {
        let entries = [entry("DIR\\File", "YQ=="), entry("dir//file", "Yg==")];
        assert_eq!(
            validate_and_decode_files(&entries),
            Err(UploadError::DuplicatePath("dir//file".to_owned()))
        );
    }

    #[test]
    fn rejects_oversize_file() {
        let content = "AAAA".repeat(MAX_UPLOAD_FILE_BYTES / 3 + 1);
        assert_eq!(
            validate_and_decode_files(&[entry("file", &content)]),
            Err(UploadError::FileTooLarge {
                path: "file".to_owned(),
                bytes: content.len() / 4 * 3,
            })
        );
    }

    #[test]
    fn rejects_invalid_base64() {
        for content in [
            "Zg", "Zg==\n", "Z!==", "Zg=A", "Zg==AAAA", "Zh==", "Zm9=", "_w==",
        ] {
            assert!(
                matches!(
                    validate_and_decode_files(&[entry("file", content)]),
                    Err(UploadError::InvalidBase64 { .. })
                ),
                "{content:?}"
            );
        }
    }

    #[test]
    fn normalizes_and_decodes_valid_files() -> Result<(), UploadError> {
        let entries = [
            entry("src\\file.bin", "AAH//w=="),
            entry("empty", ""),
            entry("two", "Zm8="),
            entry("three", "Zm9v"),
        ];
        let files = validate_and_decode_files(&entries)?;
        assert_eq!(
            files,
            [
                ValidatedFile {
                    rel_path: PathBuf::from("src").join("file.bin"),
                    bytes: vec![0, 1, 255, 255],
                },
                ValidatedFile {
                    rel_path: PathBuf::from("empty"),
                    bytes: vec![],
                },
                ValidatedFile {
                    rel_path: PathBuf::from("two"),
                    bytes: b"fo".to_vec(),
                },
                ValidatedFile {
                    rel_path: PathBuf::from("three"),
                    bytes: b"foo".to_vec(),
                },
            ]
        );
        Ok(())
    }
}
