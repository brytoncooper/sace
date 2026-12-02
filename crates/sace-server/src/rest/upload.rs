use super::{
    RegisterRepoRequest, RestBackend, RestError, RestResult, authorize, canonical_repo_root,
    ensure_unique_repo_id, import_running, validate_repo_id,
};
use crate::AppState;
use crate::auth::Role;
use crate::folder_upload::sanitize::validate_and_decode_files;
use crate::folder_upload::stage::stage_uploaded_checkout;
use crate::folder_upload::types::{UploadError, UploadRepoRequest, UploadRepoResponse};
use crate::git_clone::{checkout_dir, discard_checkout};
use crate::repo_backend::{ImportPhase, ImportRunning};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::sync::oneshot;

/// Stage a browser-uploaded folder and start its initial import.
pub(crate) async fn upload_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<UploadRepoRequest>,
) -> Response {
    match start_upload(state, &headers, req).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn start_upload(state: AppState, headers: &HeaderMap, req: UploadRepoRequest) -> RestResult {
    let claims = authorize(&state, headers, Role::Admin, None)?;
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
    if req
        .auto_sync_interval_seconds
        .is_some_and(|seconds| !(1..=86_400).contains(&seconds))
    {
        return Err(RestError::bad_request(
            "auto_sync_interval_seconds must be between 1 and 86400",
        ));
    }
    ensure_unique_repo_id(&state, &req.repo_id)?;
    let ticket = state
        .imports
        .begin(&req.repo_id)
        .map_err(|ImportRunning| import_running(&req.repo_id))?;
    let (staged, response) = oneshot::channel();
    // The blocking task owns both the ticket and the checkout, even if the client disconnects.
    drop(tokio::task::spawn_blocking(move || {
        let (request, response) = match stage_upload(&state, req) {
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
    Ok((StatusCode::CREATED, Json(response)).into_response())
}

fn stage_upload(
    state: &AppState,
    req: UploadRepoRequest,
) -> Result<(RegisterRepoRequest, UploadRepoResponse), RestError> {
    // A competing import may have finished between the first check and ticket acquisition.
    ensure_unique_repo_id(state, &req.repo_id)?;
    let files = validate_and_decode_files(&req.files).map_err(|error| upload_error(&error))?;
    let data_dir = &state.registry.config().data_dir;
    let checkout = std::path::absolute(checkout_dir(data_dir, &req.repo_id))
        .map_err(|error| RestError::internal(format!("cannot resolve checkout path: {error}")))?;
    if let Some(parent) = checkout.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            RestError::internal(format!("cannot create checkout directory: {error}"))
        })?;
    }
    stage_uploaded_checkout(&checkout, &files, req.init_git.unwrap_or(true))
        .map_err(|error| upload_error(&error))?;
    let repo_root = canonical_repo_root(&checkout).inspect_err(|_| discard_checkout(&checkout))?;
    let response = UploadRepoResponse {
        ok: true,
        repo_id: req.repo_id.clone(),
        file_count: files.len(),
        total_bytes: files.iter().map(|file| file.bytes.len()).sum(),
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
        | UploadError::TotalTooLarge(_) => {
            RestError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
        }
        UploadError::DestinationExists(_) => RestError::conflict(message),
        UploadError::Io(_) | UploadError::GitInit(_) => RestError::internal(message),
        UploadError::EmptyUpload
        | UploadError::InvalidPath(_)
        | UploadError::DuplicatePath(_)
        | UploadError::InvalidBase64 { .. } => RestError::bad_request(message),
    }
}
