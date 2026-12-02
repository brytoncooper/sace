use serde::{Deserialize, Serialize};
use std::fmt;

pub(crate) const MAX_UPLOAD_FILES: usize = 10_000;
pub(crate) const MAX_UPLOAD_FILE_BYTES: usize = 5 * 1024 * 1024;
pub(crate) const MAX_UPLOAD_TOTAL_BYTES: usize = 100 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadFileEntry {
    pub path: String,
    pub content_base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadRepoRequest {
    pub repo_id: String,
    pub files: Vec<UploadFileEntry>,
    #[serde(default)]
    pub auto_sync_interval_seconds: Option<u64>,
    #[serde(default)]
    pub init_git: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UploadRepoResponse {
    pub ok: bool,
    pub repo_id: String,
    pub file_count: usize,
    pub total_bytes: usize,
    pub import_started: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UploadError {
    EmptyUpload,
    InvalidPath(String),
    DuplicatePath(String),
    TooManyFiles(usize),
    FileTooLarge { path: String, bytes: usize },
    TotalTooLarge(usize),
    InvalidBase64 { path: String, message: String },
    DestinationExists(String),
    Io(String),
    GitInit(String),
}

impl fmt::Display for UploadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyUpload => formatter.write_str("Upload contains no files"),
            Self::InvalidPath(path) => write!(formatter, "Invalid upload path: {path:?}"),
            Self::DuplicatePath(path) => write!(formatter, "Duplicate upload path: {path:?}"),
            Self::TooManyFiles(count) => {
                write!(
                    formatter,
                    "Upload contains {count} files (limit: {MAX_UPLOAD_FILES})"
                )
            }
            Self::FileTooLarge { path, bytes } => write!(
                formatter,
                "File {path:?} is {bytes} bytes (limit: {MAX_UPLOAD_FILE_BYTES})"
            ),
            Self::TotalTooLarge(bytes) => write!(
                formatter,
                "Upload totals {bytes} bytes (limit: {MAX_UPLOAD_TOTAL_BYTES})"
            ),
            Self::InvalidBase64 { path, message } => {
                write!(formatter, "Invalid base64 for {path:?}: {message}")
            }
            Self::DestinationExists(path) => {
                write!(formatter, "Upload destination already exists: {path:?}")
            }
            Self::Io(message) => write!(formatter, "Upload I/O error: {message}"),
            Self::GitInit(message) => write!(formatter, "Git initialization failed: {message}"),
        }
    }
}

impl std::error::Error for UploadError {}

#[cfg(test)]
mod tests {
    use super::{UploadError, UploadFileEntry, UploadRepoRequest};

    #[test]
    fn upload_request_round_trips() -> Result<(), serde_json::Error> {
        let request = UploadRepoRequest {
            repo_id: "sample".to_owned(),
            files: vec![UploadFileEntry {
                path: "src/lib.rs".to_owned(),
                content_base64: "YQ==".to_owned(),
            }],
            auto_sync_interval_seconds: Some(60),
            init_git: Some(true),
        };

        let json = serde_json::to_string(&request)?;
        assert_eq!(serde_json::from_str::<UploadRepoRequest>(&json)?, request);

        let minimal = serde_json::from_str::<UploadRepoRequest>(
            r#"{"repo_id":"sample","files":[{"path":"src/lib.rs","content_base64":"YQ=="}]}"#,
        )?;
        assert_eq!(minimal.auto_sync_interval_seconds, None);
        assert_eq!(minimal.init_git, None);
        assert!(
            serde_json::from_str::<UploadRepoRequest>(
                r#"{"repo_id":"sample","files":[],"unexpected":true}"#,
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<UploadFileEntry>(
                r#"{"path":"src/lib.rs","content_base64":"YQ==","unexpected":true}"#,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn upload_error_formats_path_and_size() {
        let error = UploadError::FileTooLarge {
            path: "src/lib.rs".to_owned(),
            bytes: 5_242_881,
        };
        assert_eq!(
            error.to_string(),
            "File \"src/lib.rs\" is 5242881 bytes (limit: 5242880)"
        );
        assert_eq!(
            UploadError::EmptyUpload.to_string(),
            "Upload contains no files"
        );
    }
}
