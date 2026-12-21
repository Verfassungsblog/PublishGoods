use crate::export::rendering_manager::{ArchivedRequest, LocalRenderingRequest, RenderingManager};
use crate::session::session_guard::Session;
use crate::templates_editor::api::safe_path_combine;
use crate::utils::api_helpers::{APIResult, ApiError, ApiErrorType};
use rocket::State;
use rocket::fs::NamedFile;
use rocket::http::Status;
use rocket::serde::json::Json;
use rocket::serde::{Deserialize, Serialize};
use std::sync::Arc;
use vb_exchange::RenderingStatus;

/// Just like [LocalRenderingRequest] but without an request_id
#[derive(Serialize, Deserialize)]
pub struct NewLocalRenderingRequest {
    /// id of the project to render
    pub project_id: uuid::Uuid,
    /// list of export formats slugs that should be rendered
    pub export_formats: Vec<String>,
    /// list of section ids to be prepared, or None if all sections should be prepared
    pub sections: Option<Vec<uuid::Uuid>>,
}

/// POST /api/export/request
/// Create a new local rendering request and add it to the queue to be sent to the next available rendering server#
///
/// Returns the [uuid::Uuid] of the created rendering request
#[post("/api/export/request", data = "<request>")]
pub async fn add_local_rendering_request(
    session: Session,
    pool: &State<sqlx::PgPool>,
    rendering_manager: &State<Arc<RenderingManager>>,
    request: Json<NewLocalRenderingRequest>,
) -> APIResult<uuid::Uuid> {
    let rendering_manager = Arc::clone(rendering_manager.inner());
    let request = request.into_inner();
    crate::permissions::check_project(pool.inner(), session.user_id, request.project_id).await?;

    // Generate request id
    let request_id = uuid::Uuid::new_v4();

    let project_id = request.project_id;
    let request = LocalRenderingRequest {
        request_id,
        project_id: request.project_id,
        export_formats: request.export_formats,
        sections: request.sections,
    };

    rendering_manager
        .rendering_queue
        .write()
        .unwrap()
        .push_back(request);
    rendering_manager.requests_archive.write().unwrap().insert(
        request_id,
        ArchivedRequest {
            project_id: Some(project_id),
            status: RenderingStatus::QueuedOnLocal,
        },
    );

    Ok(request_id.into())
}

/// Simplified version of [RenderingStatus]
#[derive(Debug, Serialize, Deserialize)]
pub enum APIRenderingStatus {
    /// Awaiting a worker to prepare the project
    QueuedOnLocal,
    /// The project is being pre-processed
    PreparingOnLocal,
    /// The project was prepared and is waiting to be sent to a rendering server
    PreparedOnLocal,
    /// The project was sent to a rendering server
    SendToRenderingServer,
    /// The rendering server requested a template needed for rendering
    RequestingTemplate,
    /// The template requested is being transmitted
    TransmittingTemplate,
    /// The project is waiting for a worker on the rendering server
    QueuedOnRendering,
    /// The rendering server is rendering the project
    Running,
    /// The rendering was successful and was saved to the server
    SavedOnLocal,
    /// The rendering failed
    Failed(String),
}

impl From<&RenderingStatus> for APIRenderingStatus {
    fn from(value: &RenderingStatus) -> Self {
        match value {
            RenderingStatus::QueuedOnLocal => APIRenderingStatus::QueuedOnRendering,
            RenderingStatus::PreparingOnLocal => APIRenderingStatus::PreparingOnLocal,
            RenderingStatus::PreparedOnLocal => APIRenderingStatus::PreparedOnLocal,
            RenderingStatus::SendToRenderingServer => APIRenderingStatus::SendToRenderingServer,
            RenderingStatus::RequestingTemplate => APIRenderingStatus::RequestingTemplate,
            RenderingStatus::TransmittingTemplate => APIRenderingStatus::TransmittingTemplate,
            RenderingStatus::QueuedOnRendering => APIRenderingStatus::QueuedOnRendering,
            RenderingStatus::Running => APIRenderingStatus::Running,
            RenderingStatus::Finished(_) => APIRenderingStatus::SavedOnLocal,
            RenderingStatus::SavedOnLocal(_, _) => APIRenderingStatus::SavedOnLocal,
            RenderingStatus::Failed(e) => APIRenderingStatus::Failed(e.to_string()),
        }
    }
}

/// GET /api/export/request/<request_id>/status
/// Get the status of the request
#[get("/api/export/request/<request_id>/status")]
pub async fn get_request_status(
    session: Session,
    request_id: &str,
    pool: &State<sqlx::PgPool>,
    rendering_manager: &State<Arc<RenderingManager>>,
) -> APIResult<APIRenderingStatus> {
    let request_id = uuid::Uuid::parse_str(request_id)?;

    let rendering_manager = Arc::clone(rendering_manager);
    check_request_access(pool, &rendering_manager, session.user_id, request_id).await?;

    let status = match rendering_manager
        .requests_archive
        .read()
        .unwrap()
        .get(&request_id)
        .map(|request| &request.status)
    {
        Some(status) => APIRenderingStatus::from(status),
        None => return Err(ApiErrorType::ResourceNotFound("rendering_request".to_string()).into()),
    };

    Ok(status.into())
}

/// GET /export/<request_id>/<filename>
/// Get a specific file from the rendering result
#[get("/export/<request_id>/<filename>")]
pub async fn get_request_result_specific_file(
    session: Session,
    request_id: &str,
    filename: &str,
    pool: &State<sqlx::PgPool>,
    rendering_manager: &State<Arc<RenderingManager>>,
) -> Result<NamedFile, Status> {
    let request_id = match uuid::Uuid::parse_str(request_id) {
        Ok(res) => res,
        Err(_) => return Err(Status::BadRequest),
    };

    // Find out if rendering request exists, is finished and where result file is
    let rendering_manager = Arc::clone(rendering_manager);
    if check_request_access(pool, &rendering_manager, session.user_id, request_id)
        .await
        .is_err()
    {
        return Err(Status::NotFound);
    }

    let path = match rendering_manager
        .requests_archive
        .read()
        .unwrap()
        .get(&request_id)
        .map(|request| &request.status)
    {
        Some(status) => match status {
            RenderingStatus::SavedOnLocal(_, folder_path) => folder_path.clone(),
            _ => return Err(Status::NotFound),
        },
        None => return Err(Status::NotFound),
    };

    let respath = match safe_path_combine(path.to_str().unwrap_or("invalid"), filename) {
        Ok(res) => res,
        Err(_) => return Err(Status::BadRequest),
    };
    match NamedFile::open(respath).await {
        Ok(res) => Ok(res),
        Err(e) => {
            eprintln!("Couldn't open rendering result file: {}", e);
            Err(Status::NotFound) //TODO: delete request entry
        }
    }
}

/// GET /export/<request_id>
/// Get the export result file
#[get("/export/<request_id>")]
pub async fn get_request_result(
    session: Session,
    request_id: &str,
    pool: &State<sqlx::PgPool>,
    rendering_manager: &State<Arc<RenderingManager>>,
) -> Result<NamedFile, Status> {
    let request_id = match uuid::Uuid::parse_str(request_id) {
        Ok(res) => res,
        Err(_) => return Err(Status::BadRequest),
    };

    // Find out if rendering request exists, is finished and where result file is
    let rendering_manager = Arc::clone(rendering_manager);
    if check_request_access(pool, &rendering_manager, session.user_id, request_id)
        .await
        .is_err()
    {
        return Err(Status::NotFound);
    }

    let path = match rendering_manager
        .requests_archive
        .read()
        .unwrap()
        .get(&request_id)
        .map(|request| &request.status)
    {
        Some(status) => match status {
            RenderingStatus::SavedOnLocal(path, _) => path.clone(),
            _ => return Err(Status::NotFound),
        },
        None => return Err(Status::NotFound),
    };
    match NamedFile::open(path).await {
        Ok(res) => Ok(res),
        Err(e) => {
            eprintln!("Couldn't open rendering result file: {}", e);
            Err(Status::NotFound) //TODO: delete request entry
        }
    }
}

/// Checks that `user_id` may access the project of the local rendering request `request_id`.
/// Requests of other projects, external rendering jobs and unknown ids are answered as not found.
async fn check_request_access(
    pool: &sqlx::PgPool,
    rendering_manager: &RenderingManager,
    user_id: uuid::Uuid,
    request_id: uuid::Uuid,
) -> Result<(), ApiError> {
    let project_id = rendering_manager
        .requests_archive
        .read()
        .unwrap()
        .get(&request_id)
        .and_then(|request| request.project_id)
        .ok_or_else(|| {
            ApiError::from(ApiErrorType::ResourceNotFound(
                "rendering_request".to_string(),
            ))
        })?;
    crate::permissions::check_project(pool, user_id, project_id).await
}
