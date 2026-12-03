//! `template_remotes`: the git remote of a template, see [`crate::templates_editor::remote`].

use super::DbError;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgExecutor;
use uuid::Uuid;

/// The git remote of a template, with its deploy key. Deliberately not `Serialize`: the private
/// key must never end up in a response or a log.
#[derive(sqlx::FromRow)]
pub struct TemplateRemote {
    pub template_id: Uuid,
    pub url: String,
    pub branch: String,
    pub auto_push: bool,
    pub public_key: String,
    pub private_key: String,
    pub host_key_sha256: Option<Vec<u8>>,
    pub last_push_at: Option<DateTime<Utc>>,
    pub last_pull_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for TemplateRemote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TemplateRemote")
            .field("template_id", &self.template_id)
            .field("url", &self.url)
            .field("branch", &self.branch)
            .field("auto_push", &self.auto_push)
            .finish_non_exhaustive()
    }
}

/// The remote of a template, if it has one.
pub async fn get<'e>(
    exec: impl PgExecutor<'e>,
    template_id: Uuid,
) -> Result<Option<TemplateRemote>, DbError> {
    Ok(
        sqlx::query_as("SELECT * FROM template_remotes WHERE template_id = $1")
            .bind(template_id)
            .fetch_optional(exec)
            .await?,
    )
}

/// Whether changes of the template are pushed automatically.
pub async fn auto_push_enabled<'e>(
    exec: impl PgExecutor<'e>,
    template_id: Uuid,
) -> Result<bool, DbError> {
    let enabled: Option<bool> =
        sqlx::query_scalar("SELECT auto_push FROM template_remotes WHERE template_id = $1")
            .bind(template_id)
            .fetch_optional(exec)
            .await?;
    Ok(enabled.unwrap_or(false))
}

/// Adds the remote of a template that has none, with its deploy key.
pub async fn create<'e>(
    exec: impl PgExecutor<'e>,
    template_id: Uuid,
    url: &str,
    branch: &str,
    auto_push: bool,
    public_key: &str,
    private_key: &str,
) -> Result<TemplateRemote, DbError> {
    Ok(sqlx::query_as(
        "INSERT INTO template_remotes (template_id, url, branch, auto_push, public_key, private_key)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING *",
    )
    .bind(template_id)
    .bind(url)
    .bind(branch)
    .bind(auto_push)
    .bind(public_key)
    .bind(private_key)
    .fetch_one(exec)
    .await?)
}

/// Changes the remote of a template. It keeps its deploy key, so changing the branch doesn't
/// invalidate the key registered at the remote. `forget_host_key` drops the remembered host key,
/// for a remote on another host.
pub async fn update<'e>(
    exec: impl PgExecutor<'e>,
    template_id: Uuid,
    url: &str,
    branch: &str,
    auto_push: bool,
    forget_host_key: bool,
) -> Result<TemplateRemote, DbError> {
    sqlx::query_as(
        "UPDATE template_remotes
         SET url = $2, branch = $3, auto_push = $4,
             host_key_sha256 = CASE WHEN $5 THEN NULL ELSE host_key_sha256 END
         WHERE template_id = $1 RETURNING *",
    )
    .bind(template_id)
    .bind(url)
    .bind(branch)
    .bind(auto_push)
    .bind(forget_host_key)
    .fetch_optional(exec)
    .await?
    .ok_or(DbError::NotFound("template remote"))
}

/// Removes the remote of a template. Fails with [`DbError::NotFound`] if it has none.
pub async fn delete<'e>(exec: impl PgExecutor<'e>, template_id: Uuid) -> Result<(), DbError> {
    let result = sqlx::query("DELETE FROM template_remotes WHERE template_id = $1")
        .bind(template_id)
        .execute(exec)
        .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound("template remote"));
    }
    Ok(())
}

/// Replaces the deploy key of a template's remote.
pub async fn set_key<'e>(
    exec: impl PgExecutor<'e>,
    template_id: Uuid,
    public_key: &str,
    private_key: &str,
) -> Result<TemplateRemote, DbError> {
    sqlx::query_as(
        "UPDATE template_remotes SET public_key = $2, private_key = $3
         WHERE template_id = $1 RETURNING *",
    )
    .bind(template_id)
    .bind(public_key)
    .bind(private_key)
    .fetch_optional(exec)
    .await?
    .ok_or(DbError::NotFound("template remote"))
}

/// Remembers (`Some`) or forgets (`None`) the host key of a template's remote.
pub async fn set_host_key<'e>(
    exec: impl PgExecutor<'e>,
    template_id: Uuid,
    host_key_sha256: Option<&[u8]>,
) -> Result<(), DbError> {
    let result =
        sqlx::query("UPDATE template_remotes SET host_key_sha256 = $2 WHERE template_id = $1")
            .bind(template_id)
            .bind(host_key_sha256)
            .execute(exec)
            .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound("template remote"));
    }
    Ok(())
}

/// A git operation of a template with its remote, see [`log_operation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, serde::Serialize)]
#[sqlx(type_name = "git_operation", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Push,
    Pull,
}

/// An entry of a template's git protocol: a push or pull and how it went.
#[derive(Debug, sqlx::FromRow, serde::Serialize)]
pub struct GitLogEntry {
    pub operation: Operation,
    pub success: bool,
    /// Why the operation failed, for the user.
    pub message: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Adds a push or pull to the protocol of a template, failed if there is an `error` message. The
/// database only keeps the newest entries. A successful one also updates `last_push_at` or
/// `last_pull_at`.
pub async fn log_operation<'e>(
    exec: impl PgExecutor<'e>,
    template_id: Uuid,
    operation: Operation,
    error: Option<&str>,
) -> Result<(), DbError> {
    sqlx::query(
        "WITH touched AS (
             UPDATE template_remotes
             SET last_push_at = CASE WHEN $2 = 'push' THEN now() ELSE last_push_at END,
                 last_pull_at = CASE WHEN $2 = 'pull' THEN now() ELSE last_pull_at END
             WHERE template_id = $1 AND $3 IS NULL
         )
         INSERT INTO template_git_log (template_id, operation, success, message)
         VALUES ($1, $2, $3 IS NULL, $3)",
    )
    .bind(template_id)
    .bind(operation)
    .bind(error)
    .execute(exec)
    .await?;
    Ok(())
}

/// The protocol of a template's pushes and pulls, newest first.
pub async fn log<'e>(
    exec: impl PgExecutor<'e>,
    template_id: Uuid,
) -> Result<Vec<GitLogEntry>, DbError> {
    Ok(sqlx::query_as(
        "SELECT operation, success, message, created_at FROM template_git_log
         WHERE template_id = $1 ORDER BY id DESC",
    )
    .bind(template_id)
    .fetch_all(exec)
    .await?)
}
