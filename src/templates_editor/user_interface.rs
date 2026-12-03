use crate::db::repositories::{teams, templates};
use crate::permissions::{AuthorizedTemplate, ResourceType, has_permission};
use crate::session::session_guard::Session;
use crate::settings::Settings;
use crate::templates_editor::remote;
use rocket::Either;
use rocket::State;
use rocket::http::Status;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Serialize)]
struct ListData {
    teams: Vec<teams::TeamOption>,
    selected_team_id: Uuid,
    templates: Vec<templates::Template>,
}

/// Loads the user's teams and resolves the team a page is about: `team_id` if given (it must be
/// one of the user's teams, else 404), otherwise the user's preferred team. Returns the team
/// options for the page's team picker (with that team selected) and the team's id.
async fn selected_team(
    pool: &PgPool,
    user_id: Uuid,
    team_id: Option<String>,
) -> Result<(Vec<teams::TeamOption>, Uuid), Status> {
    let user_teams = teams::list_for_user(pool, user_id)
        .await
        .map_err(|_| Status::InternalServerError)?;
    let selected = match team_id {
        Some(team_id) => {
            let team_id = Uuid::parse_str(&team_id).map_err(|_| Status::BadRequest)?;
            user_teams
                .iter()
                .any(|t| t.id == team_id)
                .then_some(team_id)
                .ok_or(Status::NotFound)?
        }
        None => teams::preferred_team(&user_teams)
            .map(|t| t.id)
            .ok_or(Status::NotFound)?,
    };
    Ok((teams::team_options(&user_teams, selected), selected))
}

/// Lists the templates of one of the user's teams (`team_id`, defaulting to the user's
/// preferred team).
#[get("/templates?<team_id>")]
pub async fn list_templates(
    session: Session,
    pool: &State<PgPool>,
    team_id: Option<String>,
) -> Result<rocket_dyn_templates::Template, Status> {
    let (teams, selected_team_id) = selected_team(pool.inner(), session.user_id, team_id).await?;

    let templates = templates::list_for_team(pool.inner(), selected_team_id)
        .await
        .map_err(|_| Status::InternalServerError)?;
    Ok(rocket_dyn_templates::Template::render(
        "templates",
        ListData {
            teams,
            selected_team_id,
            templates,
        },
    ))
}

/// Get a specific template
#[get("/templates/<_>")]
pub async fn get_template(
    auth: AuthorizedTemplate,
    pool: &State<PgPool>,
) -> Result<rocket_dyn_templates::Template, Status> {
    let template = templates::get(pool.inner(), auth.id)
        .await
        .map_err(|_| Status::NotFound)?;
    Ok(rocket_dyn_templates::Template::render(
        "detailed_template",
        template,
    ))
}

/// Create new template
#[get("/templates/create?<team_id>")]
pub async fn create_template(
    session: Session,
    pool: &State<PgPool>,
    team_id: Option<String>,
) -> Result<rocket_dyn_templates::Template, Status> {
    let (teams, _) = selected_team(pool.inner(), session.user_id, team_id).await?;
    Ok(rocket_dyn_templates::Template::render(
        "create_template",
        serde_json::json!({ "teams": teams }),
    ))
}

#[derive(FromForm)]
/// Represents a template creation request.
pub struct CreateTemplate {
    /// The name of the template.
    pub name: String,
    /// The description of the template.
    pub description: String,
    /// uuid of the team that owns the template
    pub team_id: String,
    /// Optional git repository the template is pulled from: it becomes the template's remote.
    pub git_url: Option<String>,
    /// Branch of `git_url`, `main` if empty.
    pub git_branch: Option<String>,
}

/// POST /templates/create
///
/// Creates a new template owned by the submitted team (which the user must be a member of) and
/// redirects to that team's template list. With a `git_url`, the repository becomes the
/// template's remote and the user is sent to the editor's git panel, to add the deploy key there
/// and pull; an unusable URL shows the form again with the error.
#[post("/templates/create", data = "<template>")]
pub async fn form_create_template(
    session: Session,
    template: rocket::form::Form<CreateTemplate>,
    pool: &State<PgPool>,
    settings: &State<Settings>,
) -> Result<Either<rocket::response::Redirect, rocket_dyn_templates::Template>, Status> {
    let team_id = Uuid::parse_str(&template.team_id).map_err(|_| Status::BadRequest)?;
    has_permission(pool, ResourceType::Team, team_id, session.user_id, None)
        .await
        .map_err(|_| Status::NotFound)?;
    let remote_settings = template
        .git_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
        .map(|url| remote::RemoteSettings {
            url: url.to_string(),
            branch: template.git_branch.clone().unwrap_or_default(),
            auto_push: false,
        });
    // a template without a name couldn't be pulled again from the repository it is pushed to
    let name = template.name.trim();
    let error = if name.is_empty() {
        Some("The template needs a name.".to_string())
    } else if let Some(remote_settings) = &remote_settings
        && let Err(error) = remote::validate(settings, remote_settings).await
    {
        match error {
            remote::RemoteError::Invalid(message) => Some(message),
            e => {
                error!("Couldn't check the git remote of a new template: {e:?}");
                return Err(Status::InternalServerError);
            }
        }
    } else {
        None
    };
    if let Some(error) = error {
        let (teams, _) =
            selected_team(pool.inner(), session.user_id, Some(team_id.to_string())).await?;
        return Ok(Either::Right(rocket_dyn_templates::Template::render(
            "create_template",
            serde_json::json!({
                "teams": teams,
                "error": error,
                "name": template.name,
                "description": template.description,
                "git_url": template.git_url,
                "git_branch": template.git_branch,
            }),
        )));
    }
    let template_id = templates::insert(pool.inner(), team_id, name, &template.description)
        .await
        .map_err(|_| Status::InternalServerError)?;
    let lock = super::git::lock(template_id).await;
    super::git::commit(pool.inner(), settings, template_id, lock, "Create template").await;
    let Some(remote_settings) = remote_settings else {
        return Ok(Either::Left(rocket::response::Redirect::to(format!(
            "/templates?team_id={team_id}"
        ))));
    };
    if let Err(e) = remote::set_remote(pool.inner(), settings, template_id, remote_settings).await {
        // checked above, so only a lookup that changed its mind or the database: the template
        // exists anyway, the remote can be set in the editor
        error!("Couldn't set the git remote of new template {template_id}: {e:?}");
    }
    Ok(Either::Left(rocket::response::Redirect::to(format!(
        "/templates/{template_id}#git"
    ))))
}
