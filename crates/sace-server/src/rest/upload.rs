use super::{
    RegisterRepoRequest, RestBackend, RestError, RestResult, authorize, canonical_repo_root,
    ensure_unique_repo_id, import_running, validate_repo_id,
};
use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::folder_upload::sanitize::{validate_and_decode_files, validate_upload_id};
use crate::folder_upload::stage::{
    SessionProgress, cancel_upload_session, finalize_upload_session, stage_upload_chunk,
    stage_uploaded_checkout, upload_staging_root,
};
use crate::folder_upload::types::{
    UploadCancelResponse, UploadChunkResponse, UploadError, UploadRepoRequest, UploadRepoResponse,
};
use crate::git_clone::{checkout_dir, discard_checkout};
use crate::repo_backend::{ImportPhase, ImportRunning};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use std::path::{Path, PathBuf};
use tokio::sync::oneshot;

/// Stage a browser-uploaded folder and start its initial import.
///
/// Without `upload_id` this is the original single-shot upload (`201 Created`). With `upload_id`
/// the folder arrives as ordered chunks: a non-final chunk is staged (`202 Accepted`), the final
/// chunk promotes the session and starts the import (`202 Accepted`), and `cancel: true` deletes
/// the partial session (`200 OK`).
pub(crate) async fn upload_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<UploadRepoRequest>,
) -> Response {
    match handle_upload(state, &headers, req).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// How one `POST /v1/repos/upload` body is processed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UploadMode {
    /// Original request carrying every file at once.
    SingleShot,
    /// Non-final chunk of a chunked session.
    Chunk { upload_id: String, index: u32 },
    /// Last chunk: stage it, promote the session and start the import.
    FinalChunk { upload_id: String, index: u32 },
    /// Abort the session and delete its staging directory.
    Cancel { upload_id: String },
}

/// Classify a request; chunk fields without a strictly valid `upload_id` are rejected.
fn upload_mode(req: &UploadRepoRequest) -> Result<UploadMode, RestError> {
    let Some(upload_id) = req.upload_id.clone() else {
        if req.chunk_index.is_some() || req.final_chunk == Some(false) || req.cancel == Some(true) {
            return Err(RestError::bad_request(
                "chunk_index, final_chunk and cancel require upload_id",
            ));
        }
        return Ok(UploadMode::SingleShot);
    };
    validate_upload_id(&upload_id).map_err(|error| upload_error(&error))?;
    if req.cancel == Some(true) {
        return Ok(UploadMode::Cancel { upload_id });
    }
    let index = req
        .chunk_index
        .ok_or_else(|| RestError::bad_request("chunk_index is required with upload_id"))?;
    Ok(if req.final_chunk.unwrap_or(true) {
        UploadMode::FinalChunk { upload_id, index }
    } else {
        UploadMode::Chunk { upload_id, index }
    })
}

async fn handle_upload(state: AppState, headers: &HeaderMap, req: UploadRepoRequest) -> RestResult {
    let claims = authorize_upload(&state, headers, &req)?;
    match upload_mode(&req)? {
        UploadMode::SingleShot => start_upload(state, claims, req, None).await,
        UploadMode::FinalChunk { upload_id, index } => {
            start_upload(state, claims, req, Some((upload_id, index))).await
        }
        UploadMode::Chunk { upload_id, index } => stage_chunk(state, req, upload_id, index).await,
        UploadMode::Cancel { upload_id } => cancel_upload(&state, req.repo_id, upload_id).await,
    }
}

/// Admin role, a valid `repo_id` of at most 64 characters, and an ACL that covers it.
fn authorize_upload(
    state: &AppState,
    headers: &HeaderMap,
    req: &UploadRepoRequest,
) -> Result<AgentClaims, RestError> {
    let claims = authorize(state, headers, Role::Admin, None)?;
    validate_repo_id(&req.repo_id)?;
    if req.repo_id.len() > 64 {
        return Err(RestError::bad_request(
            "repo_id must be at most 64 characters",
        ));
    }
    if !claims.can_access(&req.repo_id, Role::Admin) {
        return Err(RestError::forbidden(format!(
            "token is not allowed to register repo `{}`",
            req.repo_id
        )));
    }
    Ok(claims)
}

/// Stage a single-shot upload, or the final chunk of a chunked session (`chunk`), then import.
async fn start_upload(
    state: AppState,
    claims: AgentClaims,
    req: UploadRepoRequest,
    chunk: Option<(String, u32)>,
) -> RestResult {
    let preflight = validate_auto_sync(&req)
        .and_then(|()| ensure_unique_repo_id(&state, &req.repo_id))
        .and_then(|()| {
            state
                .imports
                .begin(&req.repo_id)
                .map_err(|ImportRunning| import_running(&req.repo_id))
        });
    let ticket = match preflight {
        Ok(ticket) => ticket,
        Err(error) => {
            if let Some((upload_id, _)) = chunk {
                let staging_root = upload_staging_root(&state.registry.config().data_dir);
                let repo_id = req.repo_id;
                drop(tokio::task::spawn_blocking(move || {
                    discard_session(&staging_root, &repo_id, &upload_id);
                }));
            }
            return Err(error);
        }
    };
    let status = if chunk.is_some() {
        StatusCode::ACCEPTED
    } else {
        StatusCode::CREATED
    };
    let (staged, response) = oneshot::channel();
    // The blocking task owns both the ticket and the checkout, even if the client disconnects.
    drop(tokio::task::spawn_blocking(move || {
        let upload = match chunk {
            None => stage_upload(&state, req),
            Some((upload_id, index)) => stage_final_chunk(&state, req, &upload_id, index),
        };
        let (request, response) = match upload {
            Ok(upload) => upload,
            Err(error) => {
                ticket.finish(Err(error.message.clone()));
                let _sent = staged.send(Err(error));
                return;
            }
        };
        ticket.set_phase(ImportPhase::Importing);
        let _sent = staged.send(Ok(response));
        let result = state.import_repo(&request, &claims.agent_id);
        if result.is_err()
            && let Some(checkout) = &request.repo_root
        {
            discard_checkout(checkout);
        }
        ticket.finish(result.map_err(|error| error.message));
    }));
    let response = response
        .await
        .map_err(|_| RestError::internal("upload staging task stopped"))??;
    Ok((status, Json(response)).into_response())
}

fn validate_auto_sync(req: &UploadRepoRequest) -> Result<(), RestError> {
    if req
        .auto_sync_interval_seconds
        .is_some_and(|seconds| !(1..=86_400).contains(&seconds))
    {
        return Err(RestError::bad_request(
            "auto_sync_interval_seconds must be between 1 and 86400",
        ));
    }
    Ok(())
}

fn stage_upload(
    state: &AppState,
    req: UploadRepoRequest,
) -> Result<(RegisterRepoRequest, UploadRepoResponse), RestError> {
    // A competing import may have finished between the first check and ticket acquisition.
    ensure_unique_repo_id(state, &req.repo_id)?;
    let files = validate_and_decode_files(&req.files).map_err(|error| upload_error(&error))?;
    let checkout = checkout_path(state, &req.repo_id)?;
    stage_uploaded_checkout(&checkout, &files, req.init_git.unwrap_or(true))
        .map_err(|error| upload_error(&error))?;
    let progress = SessionProgress {
        staged_files: files.len(),
        staged_bytes: files.iter().map(|file| file.bytes.len()).sum(),
    };
    registered_upload(req, &checkout, progress)
}

/// Stage the final chunk, promote the session into the checkout and build the registration.
/// Any failure discards the whole session.
fn stage_final_chunk(
    state: &AppState,
    req: UploadRepoRequest,
    upload_id: &str,
    chunk_index: u32,
) -> Result<(RegisterRepoRequest, UploadRepoResponse), RestError> {
    let staging_root = upload_staging_root(&state.registry.config().data_dir);
    let (checkout, progress) =
        promote_chunked_upload(state, &req, &staging_root, upload_id, chunk_index)
            .inspect_err(|_| discard_session(&staging_root, &req.repo_id, upload_id))?;
    registered_upload(req, &checkout, progress)
}

fn promote_chunked_upload(
    state: &AppState,
    req: &UploadRepoRequest,
    staging_root: &Path,
    upload_id: &str,
    chunk_index: u32,
) -> Result<(PathBuf, SessionProgress), RestError> {
    ensure_unique_repo_id(state, &req.repo_id)?;
    let files = validate_and_decode_files(&req.files).map_err(|error| upload_error(&error))?;
    let now_ms = state.clock.now_ms();
    stage_upload_chunk(
        staging_root,
        &req.repo_id,
        upload_id,
        chunk_index,
        &files,
        now_ms,
    )
    .map_err(|error| upload_error(&error))?;
    drop(files);
    let checkout = checkout_path(state, &req.repo_id)?;
    let progress = finalize_upload_session(
        staging_root,
        &req.repo_id,
        upload_id,
        &checkout,
        req.init_git.unwrap_or(true),
    )
    .map_err(|error| upload_error(&error))?;
    Ok((checkout, progress))
}

/// Stage one non-final chunk on a blocking thread and report cumulative progress.
async fn stage_chunk(
    state: AppState,
    req: UploadRepoRequest,
    upload_id: String,
    chunk_index: u32,
) -> RestResult {
    let response = tokio::task::spawn_blocking(move || {
        stage_chunk_blocking(&state, &req, upload_id, chunk_index)
    })
    .await
    .map_err(|_| RestError::internal("upload staging task stopped"))??;
    Ok((StatusCode::ACCEPTED, Json(response)).into_response())
}

fn stage_chunk_blocking(
    state: &AppState,
    req: &UploadRepoRequest,
    upload_id: String,
    chunk_index: u32,
) -> Result<UploadChunkResponse, RestError> {
    let staging_root = upload_staging_root(&state.registry.config().data_dir);
    let now_ms = state.clock.now_ms();
    let progress = ensure_unique_repo_id(state, &req.repo_id)
        .and_then(|()| validate_and_decode_files(&req.files).map_err(|error| upload_error(&error)))
        .and_then(|files| {
            let staged = stage_upload_chunk(
                &staging_root,
                &req.repo_id,
                &upload_id,
                chunk_index,
                &files,
                now_ms,
            );
            staged.map_err(|error| upload_error(&error))
        })
        .inspect_err(|_| discard_session(&staging_root, &req.repo_id, &upload_id))?;
    Ok(UploadChunkResponse {
        ok: true,
        upload_id,
        chunk_index,
        staged_files: progress.staged_files,
        staged_bytes: progress.staged_bytes,
    })
}

/// Delete a chunked session's staging directory (`200 OK` even when it was already gone).
async fn cancel_upload(state: &AppState, repo_id: String, upload_id: String) -> RestResult {
    let staging_root = upload_staging_root(&state.registry.config().data_dir);
    let session_id = upload_id.clone();
    tokio::task::spawn_blocking(move || {
        cancel_upload_session(&staging_root, &repo_id, &session_id)
    })
    .await
    .map_err(|_| RestError::internal("upload cleanup task stopped"))?
    .map_err(|error| upload_error(&error))?;
    let body = UploadCancelResponse {
        ok: true,
        cancelled: true,
        upload_id,
    };
    Ok((StatusCode::OK, Json(body)).into_response())
}

/// Best-effort removal of a chunked session after a failed request.
fn discard_session(staging_root: &Path, repo_id: &str, upload_id: &str) {
    let _removed = cancel_upload_session(staging_root, repo_id, upload_id);
}

/// Absolute server-managed checkout path of `repo_id`, with its parent directory created.
fn checkout_path(state: &AppState, repo_id: &str) -> Result<PathBuf, RestError> {
    let data_dir = &state.registry.config().data_dir;
    let checkout = std::path::absolute(checkout_dir(data_dir, repo_id))
        .map_err(|error| RestError::internal(format!("cannot resolve checkout path: {error}")))?;
    if let Some(parent) = checkout.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            RestError::internal(format!("cannot create checkout directory: {error}"))
        })?;
    }
    Ok(checkout)
}

fn registered_upload(
    req: UploadRepoRequest,
    checkout: &Path,
    progress: SessionProgress,
) -> Result<(RegisterRepoRequest, UploadRepoResponse), RestError> {
    let repo_root = canonical_repo_root(checkout).inspect_err(|_| discard_checkout(checkout))?;
    let response = UploadRepoResponse {
        ok: true,
        repo_id: req.repo_id.clone(),
        file_count: progress.staged_files,
        total_bytes: progress.staged_bytes,
        import_started: true,
    };
    let request = RegisterRepoRequest {
        repo_id: req.repo_id,
        db_path: None,
        repo_root: Some(repo_root),
        auto_sync_secs: req.auto_sync_interval_seconds,
        adapters: Vec::new(),
        default_text_fallback: None,
        import: true,
        async_import: true,
        git_url: None,
        git_token: None,
    };
    Ok((request, response))
}

fn upload_error(error: &UploadError) -> RestError {
    let message = error.to_string();
    match error {
        UploadError::TooManyFiles(_)
        | UploadError::FileTooLarge { .. }
        | UploadError::TotalTooLarge(_)
        | UploadError::SessionTooManyFiles(_)
        | UploadError::SessionTooLarge(_) => {
            RestError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
        }
        UploadError::DestinationExists(_) | UploadError::ChunkOutOfOrder { .. } => {
            RestError::conflict(message)
        }
        UploadError::SessionNotFound(_) => {
            RestError::new(StatusCode::NOT_FOUND, "upload_session_not_found", message)
        }
        UploadError::Io(_) | UploadError::GitInit(_) => RestError::internal(message),
        UploadError::EmptyUpload
        | UploadError::InvalidPath(_)
        | UploadError::DuplicatePath(_)
        | UploadError::InvalidBase64 { .. }
        | UploadError::InvalidUploadId(_) => RestError::bad_request(message),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::{UploadMode, upload_error, upload_mode};
    use crate::folder_upload::types::{UploadError, UploadRepoRequest};

    fn chunk_request(
        upload_id: Option<&str>,
        chunk_index: Option<u32>,
        final_chunk: Option<bool>,
        cancel: Option<bool>,
    ) -> UploadRepoRequest {
        UploadRepoRequest {
            repo_id: "sample".to_owned(),
            files: Vec::new(),
            auto_sync_interval_seconds: None,
            init_git: None,
            upload_id: upload_id.map(str::to_owned),
            chunk_index,
            final_chunk,
            cancel,
        }
    }

    fn status(req: &UploadRepoRequest) -> Result<UploadMode, StatusCode> {
        upload_mode(req).map_err(|error| error.status)
    }

    #[test]
    fn legacy_single_shot_body_stays_single_shot() -> Result<(), serde_json::Error> {
        let legacy = serde_json::from_str::<UploadRepoRequest>(
            r#"{"repo_id":"sample","files":[{"path":"a.rs","content_base64":"YQ=="}],"init_git":true}"#,
        )?;
        assert_eq!(status(&legacy), Ok(UploadMode::SingleShot));
        assert_eq!(
            status(&chunk_request(None, None, Some(true), Some(false))),
            Ok(UploadMode::SingleShot)
        );
        Ok(())
    }

    #[test]
    fn classifies_chunked_requests() {
        let upload_id = "0123abcd".to_owned();
        assert_eq!(
            status(&chunk_request(Some("0123abcd"), Some(2), Some(false), None)),
            Ok(UploadMode::Chunk {
                upload_id: upload_id.clone(),
                index: 2
            })
        );
        for final_chunk in [None, Some(true)] {
            assert_eq!(
                status(&chunk_request(Some("0123abcd"), Some(5), final_chunk, None)),
                Ok(UploadMode::FinalChunk {
                    upload_id: upload_id.clone(),
                    index: 5
                })
            );
        }
        assert_eq!(
            status(&chunk_request(Some("0123abcd"), None, None, Some(true))),
            Ok(UploadMode::Cancel { upload_id })
        );
    }

    #[test]
    fn rejects_invalid_or_traversal_upload_ids() {
        for id in [
            "",
            "short",
            "../../etc/passwd",
            "abcd/efgh",
            "abcdefgh/..",
            "..\\..\\windows",
            "abcdefgh.",
        ] {
            for cancel in [None, Some(true)] {
                assert_eq!(
                    status(&chunk_request(Some(id), Some(0), None, cancel)),
                    Err(StatusCode::BAD_REQUEST),
                    "{id:?}"
                );
            }
        }
    }

    #[test]
    fn rejects_incomplete_chunk_fields() {
        for req in [
            chunk_request(None, Some(0), None, None),
            chunk_request(None, None, Some(false), None),
            chunk_request(None, None, None, Some(true)),
            chunk_request(Some("0123abcd"), None, Some(false), None),
        ] {
            assert_eq!(status(&req), Err(StatusCode::BAD_REQUEST), "{req:?}");
        }
    }

    #[test]
    fn maps_upload_errors_to_http_statuses() {
        for (error, expected) in [
            (
                UploadError::SessionTooLarge(1),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                UploadError::SessionTooManyFiles(1),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (UploadError::TotalTooLarge(1), StatusCode::PAYLOAD_TOO_LARGE),
            (
                UploadError::SessionNotFound("0123abcd".to_owned()),
                StatusCode::NOT_FOUND,
            ),
            (
                UploadError::ChunkOutOfOrder {
                    expected: 1,
                    received: 2,
                },
                StatusCode::CONFLICT,
            ),
            (
                UploadError::DestinationExists("checkout".to_owned()),
                StatusCode::CONFLICT,
            ),
            (
                UploadError::InvalidUploadId("..".to_owned()),
                StatusCode::BAD_REQUEST,
            ),
            (
                UploadError::Io("disk".to_owned()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(upload_error(&error).status, expected, "{error}");
        }
    }
}
