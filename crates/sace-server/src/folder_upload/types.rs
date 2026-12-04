use std::fmt;

/// Rejections from the shared path / session-token validators in [`super::sanitize`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UploadError {
    InvalidPath(String),
    InvalidUploadId(String),
}

impl fmt::Display for UploadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(path) => write!(formatter, "Invalid upload path: {path:?}"),
            Self::InvalidUploadId(id) => write!(
                formatter,
                "Invalid upload_id {id:?}: expected 8-64 characters of [A-Za-z0-9_-]"
            ),
        }
    }
}

impl std::error::Error for UploadError {}

#[cfg(test)]
mod tests {
    use super::UploadError;

    #[test]
    fn upload_error_formats_path_and_id() {
        assert_eq!(
            UploadError::InvalidPath("../x".to_owned()).to_string(),
            "Invalid upload path: \"../x\""
        );
        assert_eq!(
            UploadError::InvalidUploadId("short".to_owned()).to_string(),
            "Invalid upload_id \"short\": expected 8-64 characters of [A-Za-z0-9_-]"
        );
    }
}
