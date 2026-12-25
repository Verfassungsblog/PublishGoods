//! API endpoints for the git remote of a template, see [`super::remote`]. Any member of the
//! template's team may use them, like every other part of the template editor.

use crate::permissions::AuthorizedTemplate;
use crate::projects::collab::CollabManager;
use crate::session::session_guard::Session;
use crate::settings::Settings;
use crate::templates_editor::remote::{
    self, GitStatus, PullOutcome, PushOutcome, RemoteSettings, RemoteView,
};
use crate::utils::api_helpers::APIResult;
use rocket::State;
use rocket::serde::json::Json;
use sqlx::PgPool;
use std::sync::Arc;

/// GET /api/templates/<_>/git
/// The template's remote (if any) and how it compares to the template.
#[get("/api/templates/<_>/git")]
pub async fn get_git_status(
    auth: AuthorizedTemplate,
    pool: &State<PgPool>,
    settings: &State<Settings>,
) -> APIResult<GitStatus> {
    Ok(remote::status(pool, settings, auth.id).await?.into())
}

/// PUT /api/templates/<_>/git/remote
/// Sets the template's remote. A new remote gets a new deploy key.
#[put("/api/templates/<_>/git/remote", data = "<data>")]
pub async fn set_git_remote(
    auth: AuthorizedTemplate,
    data: Json<RemoteSettings>,
    pool: &State<PgPool>,
    settings: &State<Settings>,
) -> APIResult<RemoteView> {
    Ok(
        remote::set_remote(pool, settings, auth.id, data.into_inner())
            .await?
            .into(),
    )
}

/// DELETE /api/templates/<_>/git/remote
/// Removes the template's remote and its deploy key. The template itself is not changed.
#[delete("/api/templates/<_>/git/remote")]
pub async fn delete_git_remote(
    auth: AuthorizedTemplate,
    pool: &State<PgPool>,
    settings: &State<Settings>,
) -> APIResult<()> {
    remote::delete_remote(pool, settings, auth.id).await?;
    Ok(().into())
}

/// POST /api/templates/<_>/git/remote/key
/// Replaces the deploy key of the template's remote.
#[post("/api/templates/<_>/git/remote/key")]
pub async fn regenerate_git_key(
    auth: AuthorizedTemplate,
    pool: &State<PgPool>,
) -> APIResult<RemoteView> {
    Ok(remote::regenerate_key(pool, auth.id).await?.into())
}

/// DELETE /api/templates/<_>/git/remote/host_key
/// Forgets the remembered SSH host key of the template's remote.
#[delete("/api/templates/<_>/git/remote/host_key")]
pub async fn forget_git_host_key(auth: AuthorizedTemplate, pool: &State<PgPool>) -> APIResult<()> {
    remote::forget_host_key(pool, auth.id).await?;
    Ok(().into())
}

#[derive(serde::Deserialize)]
pub struct PullRequest {
    /// Replace the template by the remote's state if both have changes the other doesn't.
    #[serde(default)]
    pub replace_local: bool,
}

/// POST /api/templates/<_>/git/pull
/// Pulls the remote's state into the template. Editors of the template's projects that are open
/// are told to reload if the layout changed.
#[post("/api/templates/<_>/git/pull", data = "<data>")]
pub async fn pull_git_remote(
    auth: AuthorizedTemplate,
    data: Json<PullRequest>,
    pool: &State<PgPool>,
    settings: &State<Settings>,
    collab: &State<Arc<CollabManager>>,
    session: Session,
) -> APIResult<PullOutcome> {
    Ok(remote::pull(
        pool,
        settings,
        collab,
        auth.id,
        data.replace_local,
        session.user_id,
    )
    .await?
    .into())
}

#[derive(serde::Deserialize)]
pub struct PushRequest {
    /// Overwrite the remote branch even if that discards commits there.
    #[serde(default)]
    pub force: bool,
}

/// POST /api/templates/<_>/git/push
/// Pushes the template to its remote.
#[post("/api/templates/<_>/git/push", data = "<data>")]
pub async fn push_git_remote(
    auth: AuthorizedTemplate,
    data: Json<PushRequest>,
    pool: &State<PgPool>,
    settings: &State<Settings>,
) -> APIResult<PushOutcome> {
    Ok(remote::push(pool, settings, auth.id, data.force)
        .await?
        .into())
}
