use crate::db::repositories::{DbError, project_sections, templates};
use crate::permissions::{AnyProjectResource, Authorized, AuthorizedProject};
use crate::projects::collab::{CollabConn, CollabManager};
use crate::projects::websocket::WebsocketManager;
use crate::session::session_guard::Session;
use crate::settings::Settings;
use crate::utils::api_helpers::{APIResult, ApiErrorType};
use bincode::{Decode, Encode};
use rocket::State;
use rocket::form::Form;
use rocket::fs::{NamedFile, TempFile};
use rocket::http::Status;
use rocket::serde::json::Json;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub mod bibliography;
pub mod get;
pub mod patch;
pub mod views;

/// Delete project
/// DELETE /api/projects/<project_id>
///
/// Also deletes a project whose conversion to v2 failed: it can't be opened, but is listed on
/// the dashboard (see `folders::get_projects_by_team`).
#[delete("/api/projects/<_>")]
pub async fn delete_project(
    auth: Authorized<AnyProjectResource>,
    settings: &State<Settings>,
    websocket_manager: &State<std::sync::Arc<WebsocketManager>>,
    pool: &State<sqlx::PgPool>,
) -> APIResult<()> {
    let project_id = auth.id;
    let pool = pool.inner();

    // Document contents live in a flat directory keyed by document id, untouched by the
    // cascading SQL delete below — enumerate them first. If the lookup fails we bail out here
    // rather than deleting the project anyway: doing so with an (incorrectly) empty id list
    // would orphan the on-disk content files with no DB row left to ever reference them again
    // for cleanup.
    let docs = project_sections::all_doc_ids(pool, project_id).await?;

    crate::db::repositories::projects::delete(pool, project_id).await?;

    // Only now that the documents don't belong to a project any more, a still connected client
    // can't load and save them again after they were evicted.
    views::delete_docs(settings.inner(), websocket_manager.inner(), &docs).await;

    // Best-effort cleanup of the project's upload directory (unrelated to the DB row).
    let uploads_path = format!("{}/projects/{}", settings.data_path, project_id);
    if let Err(e) = tokio::fs::remove_dir_all(&uploads_path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            "Couldn't delete upload directory for project {}: {}",
            project_id, e
        );
    }

    Ok(().into())
}

/// Trait for HTTP PATCH routes
pub trait Patch<P, T> {
    /// Update type T with data from P
    fn patch(&mut self, patch: P) -> T;
}

impl<P, T> Patch<Option<P>, Option<T>> for Option<T>
where
    T: Patch<P, T> + Default + Clone,
{
    fn patch(&mut self, patch: Option<P>) -> Option<T> {
        match self {
            None => patch.map(|patch| T::default().patch(patch)),
            Some(mself) => match patch {
                Some(patch) => Some(mself.patch(patch)),
                None => Some(mself.clone()),
            },
        }
    }
}

#[derive(FromForm)]
pub struct ImageUpload<'a> {
    image: TempFile<'a>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct ImageUploadResponse {
    success: u8,
    file: Option<UploadedImage>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Encode, Decode)]
pub struct UploadedImage {
    pub url: String,
    pub filename: String,
    //TODO: add more fields if neede here, e.g. height alignment etc.
}

/// The path of the upload `filename` (user input) of a project, `None` unless `filename` is a
/// plain file name, so it can't leave the project's upload directory
fn upload_path(settings: &Settings, project_id: uuid::Uuid, filename: &str) -> Option<PathBuf> {
    let plain = std::path::Path::new(filename).file_name()? == filename;
    plain.then(|| settings.project_uploads_dir(project_id).join(filename))
}

/// Upload image via multipart form
/// Endpoint for EditorJS image upload
/// POST /api/projects/<project_id>/uploads
#[post("/api/projects/<_>/uploads", data = "<form>")]
pub async fn upload_to_project(
    form: Form<ImageUpload<'_>>,
    settings: &State<Settings>,
    auth: AuthorizedProject,
) -> Json<ImageUploadResponse> {
    let project_id = auth.id;
    let dir = settings.project_uploads_dir(project_id);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        error!("Couldn't create folder for project uploads: {e}");
        return Json(ImageUploadResponse::default());
    }

    let mut image = form.into_inner().image;
    // stored under a new id, the original name isn't kept
    let filename = uuid::Uuid::new_v4().to_string();
    match image.move_copy_to(dir.join(&filename)).await {
        Ok(_) => Json(ImageUploadResponse {
            success: 1,
            file: Some(UploadedImage {
                url: format!("/api/projects/{project_id}/uploads/{filename}"),
                filename,
            }),
        }),
        Err(e) => {
            error!("Couldn't save image: {e}");
            Json(ImageUploadResponse::default())
        }
    }
}

/// Delete a uploaded file
/// DELETE /api/projects/<project_id>/uploads/<filename>
/// A file still referenced by a value of the project is kept, e.g. if the write removing the
/// reference hasn't been saved (yet): it is deleted with its last reference, see
/// [`views::delete_uploads`].
#[delete("/api/projects/<_>/uploads/<filename>")]
pub async fn delete_project_upload(
    filename: &str,
    settings: &State<Settings>,
    pool: &State<sqlx::PgPool>,
    auth: AuthorizedProject,
) -> APIResult<()> {
    let path = upload_path(settings, auth.id, filename)
        .ok_or_else(|| ApiErrorType::UnparsableParameter("filename".to_string()))?;
    // no value may reference the file until it is deleted
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    project_sections::lock_project(&mut tx, auth.id).await?;
    if let Ok(file) = uuid::Uuid::parse_str(filename)
        && project_sections::unreferenced_files(&mut *tx, auth.id, &[file])
            .await?
            .is_empty()
    {
        return Ok(().into());
    }
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    tx.commit().await.map_err(DbError::from)?;
    Ok(().into())
}

/// GET /api/projects/<project_id>/uploads/<filename>
#[get("/api/projects/<_>/uploads/<filename>")]
pub async fn get_project_upload(
    filename: &str,
    settings: &State<Settings>,
    auth: AuthorizedProject,
) -> Result<NamedFile, Status> {
    let path = upload_path(settings, auth.id, filename).ok_or(Status::NotFound)?;
    NamedFile::open(path).await.map_err(|_| Status::NotFound)
}

/// Get the id of the template currently set in project
/// GET /api/projects/<project_id>/template
#[get("/api/projects/<_>/template")]
pub async fn get_project_template(
    pool: &State<sqlx::PgPool>,
    auth: AuthorizedProject,
) -> APIResult<Option<uuid::Uuid>> {
    let project_id = auth.id;
    let template_id =
        crate::db::repositories::projects::get_template_id(pool.inner(), project_id).await?;
    Ok(template_id.into())
}

/// Set project's template to the specified template_id
/// PUT /api/projects/<project_id>/template
///
/// The template must be owned by the team the project belongs to (enforced by
/// [`crate::db::repositories::projects::update_template`]); any other template is
/// `ResourceNotFound`.
///
/// All field locks of the project are dropped and the connected editors are told to reload (see
/// `projects::collab`).
#[put("/api/projects/<_>/template", data = "<template_id>")]
pub async fn set_project_template(
    template_id: Json<uuid::Uuid>,
    pool: &State<sqlx::PgPool>,
    collab: &State<std::sync::Arc<CollabManager>>,
    conn: CollabConn,
    session: Session,
    auth: AuthorizedProject,
) -> APIResult<()> {
    let template_id = template_id.into_inner();
    let project_id = auth.id;
    let pool = pool.inner();
    let changed =
        crate::db::repositories::projects::update_template(pool, project_id, Some(template_id))
            .await?;
    // the current template set again changes nothing, the editors keep their locks
    if !changed {
        return Ok(().into());
    }
    // Sections the new layout requires are created, the ones it doesn't know are kept as orphans
    project_sections::template_changed(pool, project_id).await?;
    collab
        .template_changed(pool, &[project_id], conn.0, Some(session.user_id))
        .await;
    Ok(().into())
}

/// List the templates the project may use, i.e. those of the team owning the project
/// GET /api/projects/<project_id>/templates
#[get("/api/projects/<_>/templates")]
pub async fn list_project_templates(
    pool: &State<sqlx::PgPool>,
    auth: AuthorizedProject,
) -> APIResult<Vec<templates::Template>> {
    let project_id = auth.id;
    Ok(templates::list_for_project(pool.inner(), project_id)
        .await?
        .into())
}

/// List the templates of all teams the user is a member of
/// GET /api/templates
#[get("/api/templates")]
pub async fn list_templates(
    session: Session,
    pool: &State<sqlx::PgPool>,
) -> APIResult<Vec<templates::Template>> {
    Ok(templates::list_for_user(pool.inner(), session.user_id)
        .await?
        .into())
}
