use crate::db::repositories::DbError;
use crate::db::repositories::{project_sections, projects};
use crate::permissions::AuthorizedProject;
use crate::utils::api_helpers::APIResult;
use rocket::State;
use rocket::serde::json::Json;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// Request body for [`patch_project`]: any field left as `None` is left untouched.
/// The title, metadata, settings and sections are values of the project's sections, patched
/// through `PATCH /api/projects/<id>/sections` (see `api::views`).
#[derive(Debug, Serialize, Deserialize)]
pub struct PatchProjectData {
    /// Optionally patched Project Description
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "::serde_with::rust::double_option"
    )]
    pub description: Option<Option<String>>,
    /// Optionally patched template_id
    pub template_id: Option<uuid::Uuid>,
}

/// Applies a partial update to a project's description and template id in one transaction.
#[patch("/api/projects/<_>", data = "<patch>")]
pub async fn patch_project(
    patch: Json<PatchProjectData>,
    auth: AuthorizedProject,
    pool: &State<PgPool>,
) -> APIResult<()> {
    let id = auth.id;
    let pool = pool.inner();
    let patch = patch.into_inner();

    let mut tx = pool.begin().await.map_err(DbError::from)?;
    if let Some(description) = patch.description {
        projects::update_description(&mut *tx, id, description.as_deref()).await?;
    }
    let template_changed = patch.template_id.is_some();
    if let Some(template_id) = patch.template_id {
        projects::update_template(&mut *tx, id, Some(template_id)).await?;
    }
    tx.commit().await.map_err(DbError::from)?;

    // Sections the new layout requires are created, the ones it doesn't know are kept as orphans
    if template_changed {
        let layout = project_sections::layout_for(pool, id).await?;
        project_sections::reconcile(pool, id, &layout).await?;
    }

    Ok(().into())
}
