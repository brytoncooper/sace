use serde::{Deserialize, Serialize};
use std::fmt;

pub(crate) const MAX_UPLOAD_FILES: usize = 10_000;
pub(crate) const MAX_UPLOAD_FILE_BYTES: usize = 5 * 1024 * 1024;
pub(crate) const MAX_UPLOAD_TOTAL_BYTES: usize = 100 * 1024 * 1024;

/// Cumulative file cap across every chunk of one chunked upload session.
pub(crate) const MAX_SESSION_FILES: usize = 12_000;

/// Cumulative decoded-byte cap across every chunk of one chunked upload session.
pub(crate) const MAX_SESSION_TOTAL_BYTES: usize = 128 * 1024 * 1024;

/// Chunked upload sessions left untouched for this long are purged.
pub(crate) const STALE_SESSION_SECS: u64 = 30 * 60;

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
    /// Client-generated chunked-session token (`[A-Za-z0-9_-]{8,64}`); `None` keeps the
    /// original single-shot upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_id: Option<String>,
    /// Zero-based, strictly sequential chunk number (required with `upload_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_index: Option<u32>,
    /// `Some(false)` stages the chunk only; `None` / `Some(true)` finalizes the upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_chunk: Option<bool>,
    /// `Some(true)` deletes the partial staging session of `upload_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UploadRepoResponse {
    pub ok: bool,
    pub repo_id: String,
    pub file_count: usize,
    pub total_bytes: usize,
    pub import_started: bool,
}

/// `202 Accepted` body for a staged, non-final chunk of a chunked upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UploadChunkResponse {
    pub ok: bool,
    pub upload_id: String,
    pub chunk_index: u32,
    pub staged_files: usize,
    pub staged_bytes: usize,
}

/// `200 OK` body after a chunked upload session is cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UploadCancelResponse {
    pub ok: bool,
    pub cancelled: bool,
    pub upload_id: String,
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
    InvalidUploadId(String),
    SessionNotFound(String),
    ChunkOutOfOrder { expected: u32, received: u32 },
    SessionTooManyFiles(usize),
    SessionTooLarge(usize),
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
            Self::InvalidUploadId(id) => write!(
                formatter,
                "Invalid upload_id {id:?}: expected 8-64 characters of [A-Za-z0-9_-]"
            ),
            Self::SessionNotFound(id) => {
                write!(
                    formatter,
                    "Upload session {id:?} was not found or has expired"
                )
            }
            Self::ChunkOutOfOrder { expected, received } => write!(
                formatter,
                "Upload chunk {received} arrived out of order (expected chunk {expected})"
            ),
            Self::SessionTooManyFiles(count) => write!(
                formatter,
                "Upload session contains {count} files (limit: {MAX_SESSION_FILES})"
            ),
            Self::SessionTooLarge(bytes) => write!(
                formatter,
                "Upload session totals {bytes} bytes (limit: {MAX_SESSION_TOTAL_BYTES})"
            ),
        }
    }
}

impl std::error::Error for UploadError {}

#[cfg(test)]
mod tests {
    use super::{UploadChunkResponse, UploadError, UploadFileEntry, UploadRepoRequest};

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
            upload_id: Some("0123abcd".to_owned()),
            chunk_index: Some(3),
            final_chunk: Some(false),
            cancel: None,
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
    fn single_shot_request_leaves_chunk_fields_unset() -> Result<(), serde_json::Error> {
        let legacy = serde_json::from_str::<UploadRepoRequest>(
            r#"{"repo_id":"sample","files":[],"init_git":true,"auto_sync_interval_seconds":30}"#,
        )?;
        assert_eq!(legacy.upload_id, None);
        assert_eq!(legacy.chunk_index, None);
        assert_eq!(legacy.final_chunk, None);
        assert_eq!(legacy.cancel, None);
        let json = serde_json::to_string(&legacy)?;
        for field in ["upload_id", "chunk_index", "final_chunk", "cancel"] {
            assert!(
                !json.contains(field),
                "{field} serialized for a single-shot request"
            );
        }
        Ok(())
    }

    #[test]
    fn chunk_response_serializes_progress() -> Result<(), serde_json::Error> {
        let response = UploadChunkResponse {
            ok: true,
            upload_id: "0123abcd".to_owned(),
            chunk_index: 2,
            staged_files: 80,
            staged_bytes: 4096,
        };
        assert_eq!(
            serde_json::to_string(&response)?,
            r#"{"ok":true,"upload_id":"0123abcd","chunk_index":2,"staged_files":80,"staged_bytes":4096}"#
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
        assert_eq!(
            UploadError::SessionTooLarge(134_217_729).to_string(),
            "Upload session totals 134217729 bytes (limit: 134217728)"
        );
        assert_eq!(
            UploadError::ChunkOutOfOrder {
                expected: 1,
                received: 3
            }
            .to_string(),
            "Upload chunk 3 arrived out of order (expected chunk 1)"
        );
    }
}
