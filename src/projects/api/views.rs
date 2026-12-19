//! Generic API for the content of v2 projects: the structure and fields of a project are defined
//! by the layout of its template (see [`crate::templates_editor::template::TemplateLayout`]), the
//! values are stored in `project_sections`.

use crate::db::repositories::persons as persons_repo;
use crate::db::repositories::{DbError, project_sections, projects};
use crate::db::section_content;
use crate::permissions::AuthorizedProject;
use crate::projects::websocket::WebsocketManager;
use crate::settings::Settings;
use crate::storage::project_storage::current::PersonUuidOrString;
use crate::templates_editor::template::{
    FieldRole, FieldType, FieldValue, FieldValues, ProjectViews, Section, TemplateLayout,
};
use crate::templates_editor::values::{self, Placement, ValueError};
use crate::utils::api_helpers::{APIResponse, ApiError, ApiErrorType};
use rocket::State;
use rocket::http::{ContentType, Status};
use rocket::request::Request;
use rocket::response::{self, Responder, Response};
use rocket::serde::json::Json;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::sync::Arc;
use uuid::Uuid;
use vb_exchange::projects::Person;

/// Validation errors of a patch, by section id and field name
pub type FieldErrors = BTreeMap<Uuid, BTreeMap<String, String>>;

/// Error of the views API: an [`ApiError`], or validation errors answered with 422 and the errors
/// as body (`{"errors": {section id: {field: message}}}`)
#[derive(Debug)]
pub enum ViewsError {
    Api(ApiError),
    Invalid(FieldErrors),
}

impl From<ApiError> for ViewsError {
    fn from(error: ApiError) -> Self {
        ViewsError::Api(error)
    }
}

impl From<DbError> for ViewsError {
    fn from(error: DbError) -> Self {
        ViewsError::Api(error.into())
    }
}

impl From<std::io::Error> for ViewsError {
    fn from(error: std::io::Error) -> Self {
        ViewsError::Api(error.into())
    }
}

impl<'r> Responder<'r, 'static> for ViewsError {
    fn respond_to(self, request: &'r Request<'_>) -> response::Result<'static> {
        match self {
            ViewsError::Api(error) => error.respond_to(request),
            ViewsError::Invalid(errors) => {
                #[derive(Serialize)]
                struct Body {
                    errors: FieldErrors,
                }
                let body = serde_json::to_string(&Body { errors }).expect("serializable");
                Response::build()
                    .status(Status::UnprocessableEntity)
                    .header(ContentType::JSON)
                    .sized_body(body.len(), Cursor::new(body))
                    .ok()
            }
        }
    }
}

pub type ViewsResult<T> = Result<APIResponse<T>, ViewsError>;

fn bad_request(message: impl Into<String>) -> ViewsError {
    ViewsError::Api(ApiErrorType::BadRequest(message.into()).into())
}

fn conflict(message: impl Into<String>) -> ViewsError {
    ViewsError::Api(ApiErrorType::Conflict(message.into()).into())
}

#[derive(Serialize, Debug)]
pub struct ProjectLayout {
    pub template_id: Option<Uuid>,
    pub layout: TemplateLayout,
}

/// GET /api/projects/<project_id>/layout
#[get("/api/projects/<_>/layout")]
pub async fn get_layout(
    pool: &State<PgPool>,
    auth: AuthorizedProject,
) -> ViewsResult<ProjectLayout> {
    let pool = pool.inner();
    Ok(ProjectLayout {
        template_id: projects::get_template_id(pool, auth.id).await?,
        layout: project_sections::layout_for(pool, auth.id).await?,
    }
    .into())
}

/// A section in the tree of a project, without values
#[derive(Serialize, Debug, PartialEq)]
pub struct TreeNode {
    pub id: Uuid,
    pub view: String,
    /// Root view name of root sections, sub view name of sub sections, `None` for children
    pub slot: Option<String>,
    /// Value of the `Title` role, the label (or name) of the view if there is none
    pub title: String,
    /// Doesn't fit the layout (any more), e.g. after switching the template. Can only be deleted.
    pub orphaned: bool,
    /// Sections of the sub views, in the order of the view's `sub_views`
    pub sub: Vec<TreeNode>,
    pub children: Vec<TreeNode>,
}

/// The tree of a project in editor order: roots in the order of `root_views`, orphaned ones last
pub fn tree_nodes(layout: &TemplateLayout, tree: &ProjectViews) -> Vec<TreeNode> {
    let mut roots: Vec<(&String, &Section)> = tree.0.iter().collect();
    sort_by_layout(&mut roots, &layout.root_views);
    roots
        .into_iter()
        .map(|(slot, section)| {
            let orphaned = values::orphaned(layout, &section.view, Placement::Root { slot });
            node(layout, section, Some(slot.clone()), orphaned)
        })
        .collect()
}

/// Sorts slotted sections by the position of their slot in `order`, unknown slots last (by name)
fn sort_by_layout(sections: &mut [(&String, &Section)], order: &[String]) {
    sections.sort_by_key(|(slot, _)| {
        (
            order
                .iter()
                .position(|name| name == *slot)
                .unwrap_or(usize::MAX),
            (*slot).clone(),
        )
    });
}

fn node(
    layout: &TemplateLayout,
    section: &Section,
    slot: Option<String>,
    orphaned: bool,
) -> TreeNode {
    let mut sub: Vec<(&String, &Section)> = section.sub_sections.iter().collect();
    let sub_order = layout
        .view(&section.view)
        .map(|view| view.sub_views.as_slice())
        .unwrap_or_default();
    sort_by_layout(&mut sub, sub_order);
    TreeNode {
        id: section.id,
        view: section.view.clone(),
        slot,
        title: section_title(layout, section),
        orphaned,
        sub: sub
            .into_iter()
            .map(|(slot, sub_section)| {
                let orphaned = orphaned
                    || values::orphaned(
                        layout,
                        &sub_section.view,
                        Placement::Sub {
                            parent_view: &section.view,
                            slot,
                        },
                    );
                node(layout, sub_section, Some(slot.clone()), orphaned)
            })
            .collect(),
        children: section
            .children
            .iter()
            .map(|child| {
                let orphaned = orphaned
                    || values::orphaned(
                        layout,
                        &child.view,
                        Placement::Child {
                            parent_view: &section.view,
                        },
                    );
                node(layout, child, None, orphaned)
            })
            .collect(),
    }
}

/// The value of the `Title` role of the section, else the label or name of its view
pub fn section_title(layout: &TemplateLayout, section: &Section) -> String {
    let title = values::role_field(layout, &section.view, FieldRole::Title).and_then(|field| {
        match field.get(section) {
            Some(FieldValue::Text(text)) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        }
    });
    title.unwrap_or_else(|| match layout.view(&section.view) {
        Some(view) => view.label.clone().unwrap_or_else(|| view.name.clone()),
        None => section.view.clone(),
    })
}

/// GET /api/projects/<project_id>/tree
/// Creates missing sections required by the layout first (see `values::reconcile`).
#[get("/api/projects/<_>/tree")]
pub async fn get_tree(pool: &State<PgPool>, auth: AuthorizedProject) -> ViewsResult<Vec<TreeNode>> {
    let pool = pool.inner();
    let layout = project_sections::layout_for(pool, auth.id).await?;
    let tree = project_sections::reconcile(pool, auth.id, &layout).await?;
    Ok(tree_nodes(&layout, &tree).into())
}

#[derive(Serialize, Debug)]
pub struct SectionValues {
    pub id: Uuid,
    pub view: String,
    pub parent_id: Option<Uuid>,
    /// Only the values that fit the view's fields (see `values::compatible_values`)
    pub values: FieldValues,
    /// The persons referenced by id in `values` if requested with `expand=persons`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persons: Option<HashMap<Uuid, Person>>,
}

/// GET /api/projects/<project_id>/sections/<section_id>?expand=persons
#[get("/api/projects/<_>/sections/<section_id>?<expand>")]
pub async fn get_section(
    section_id: &str,
    expand: Option<&str>,
    pool: &State<PgPool>,
    auth: AuthorizedProject,
) -> ViewsResult<SectionValues> {
    let pool = pool.inner();
    let section_id = Uuid::parse_str(section_id).map_err(ApiError::from)?;
    let layout = project_sections::layout_for(pool, auth.id).await?;
    let row = project_sections::get(pool, auth.id, section_id).await?;
    let values = match layout.view(&row.view) {
        Some(view) => values::compatible_values(&view.fields, &row.values),
        None => FieldValues::default(),
    };
    let persons = if expand.is_some_and(|expand| expand.split(',').any(|e| e == "persons")) {
        let mut persons = HashMap::new();
        for id in project_sections::person_ids(&values) {
            if let std::collections::hash_map::Entry::Vacant(entry) = persons.entry(id) {
                entry.insert(persons_repo::get(pool, id).await?);
            }
        }
        Some(persons)
    } else {
        None
    };
    Ok(SectionValues {
        id: row.id,
        view: row.view,
        parent_id: row.parent_id,
        values,
        persons,
    }
    .into())
}

/// Body of the patch route: values by section id and field name, `null` removes the value
pub type SectionsPatch = HashMap<Uuid, HashMap<String, Option<FieldValue>>>;

/// A checked patch of one section
struct SectionWrite {
    id: Uuid,
    set: FieldValues,
    remove: Vec<String>,
}

/// PATCH /api/projects/<project_id>/sections
/// Sets (or with `null` removes) values of fields of several sections in one transaction. Every
/// value is validated against its field first, invalid values are answered with 422 and the
/// errors by section and field.
#[patch("/api/projects/<_>/sections", data = "<patch>")]
pub async fn patch_sections(
    patch: Json<SectionsPatch>,
    pool: &State<PgPool>,
    settings: &State<Settings>,
    auth: AuthorizedProject,
) -> ViewsResult<HashMap<Uuid, FieldValues>> {
    let pool = pool.inner();
    let project_id = auth.id;
    let layout = project_sections::layout_for(pool, project_id).await?;

    let mut errors = FieldErrors::new();
    let mut writes = Vec::new();
    let mut persons = Vec::new();
    for (section_id, fields) in patch.into_inner() {
        let row = project_sections::get(pool, project_id, section_id).await?;
        let Some(view) = layout.view(&row.view) else {
            return Err(conflict("the section doesn't fit the template any more"));
        };
        let mut write = SectionWrite {
            id: section_id,
            set: FieldValues::default(),
            remove: vec![],
        };
        let mut error = |field: &str, message: String| {
            errors
                .entry(section_id)
                .or_default()
                .insert(field.to_string(), message);
        };
        for (name, value) in fields {
            let Some(field) = values::find_field(&view.fields, &name) else {
                error(&name, ValueError::UnknownField(name.clone()).to_string());
                continue;
            };
            if matches!(field.field_type, FieldType::BlockEditor) {
                error(&name, ValueError::ServerAssigned.to_string());
                continue;
            }
            let stored = row.values.0.get(&name);
            let FieldType::FieldGroup {
                fields: group_fields,
            } = &field.field_type
            else {
                match value {
                    Some(value) => match values::validate_value(field, &value) {
                        Ok(()) => {
                            write.set.0.insert(name, value);
                        }
                        Err(e) => error(&name, e.to_string()),
                    },
                    None => write.remove.push(name),
                }
                continue;
            };
            // groups keep their documents, also when removed
            let stored_group = match stored {
                Some(FieldValue::Group(group)) => Some(group),
                _ => None,
            };
            let mut value = value.unwrap_or_else(|| FieldValue::Group(FieldValues::default()));
            if let FieldValue::Group(group) = &mut value {
                values::restore_docs(group_fields, group, None);
            }
            if let Err(e) = values::validate_value(field, &value) {
                error(&name, e.to_string());
                continue;
            }
            if let FieldValue::Group(group) = &mut value {
                values::restore_docs(group_fields, group, stored_group);
                if group.0.is_empty() {
                    write.remove.push(name);
                    continue;
                }
            }
            write.set.0.insert(name, value);
        }
        persons.extend(project_sections::person_ids(&write.set));
        for (file, path) in values::collect_refs(&write.set).files {
            let upload = format!(
                "{}/projects/{project_id}/uploads/{file}",
                settings.data_path
            );
            if !tokio::fs::try_exists(&upload).await.unwrap_or(false) {
                error(
                    path.split('.').next().unwrap_or(&path),
                    format!("unknown upload {file}"),
                );
            }
        }
        writes.push(write);
    }
    if !errors.is_empty() {
        return Err(ViewsError::Invalid(errors));
    }
    persons.sort();
    persons.dedup();
    let links: Vec<PersonUuidOrString> = persons
        .into_iter()
        .map(PersonUuidOrString::PersonUuid)
        .collect();
    crate::persons::ensure_linkable(pool, project_id, &links, "person").await?;

    let mut tx = pool.begin().await.map_err(DbError::from)?;
    let mut result = HashMap::new();
    for write in writes {
        let values = project_sections::write_values(
            &mut tx,
            project_id,
            write.id,
            &write.set,
            &write.remove,
            &layout,
        )
        .await?;
        result.insert(write.id, values);
    }
    tx.commit().await.map_err(DbError::from)?;
    crate::db::repositories::folders::touch_project_last_interaction(pool, project_id).await?;

    // answer with what the editor shows, like `get_section`
    for (id, values) in result.iter_mut() {
        let row = project_sections::get(pool, project_id, *id).await?;
        if let Some(view) = layout.view(&row.view) {
            *values = values::compatible_values(&view.fields, values);
        }
    }
    Ok(result.into())
}

#[derive(Deserialize, Debug)]
pub struct NewChild {
    /// One of the parent's `addable_views`
    pub view: String,
    /// Child of the parent to insert the new section after, at the end if missing
    #[serde(default)]
    pub after: Option<Uuid>,
}

/// POST /api/projects/<project_id>/sections/<parent_id>/children
/// Adds a new section of `view` as child of the section `parent_id`. Returns the new subtree.
#[post("/api/projects/<_>/sections/<parent_id>/children", data = "<child>")]
pub async fn add_child(
    parent_id: &str,
    child: Json<NewChild>,
    pool: &State<PgPool>,
    auth: AuthorizedProject,
) -> ViewsResult<TreeNode> {
    let pool = pool.inner();
    let parent_id = Uuid::parse_str(parent_id).map_err(ApiError::from)?;
    let layout = project_sections::layout_for(pool, auth.id).await?;
    let parent = project_sections::get(pool, auth.id, parent_id).await?;
    let accepted = layout
        .view(&parent.view)
        .is_some_and(|view| view.addable_views.contains(&child.view));
    if !accepted {
        return Err(bad_request(format!(
            "`{}` can't be added to `{}`",
            child.view, parent.view
        )));
    }
    let section = values::instantiate(&layout, &child.view)
        .ok_or_else(|| bad_request(format!("unknown view `{}`", child.view)))?;

    let mut tx = pool.begin().await.map_err(DbError::from)?;
    project_sections::add_child(&mut tx, auth.id, parent_id, child.after, &section).await?;
    tx.commit().await.map_err(DbError::from)?;
    Ok(node(&layout, &section, None, false).into())
}

/// Whether the section is a child or doesn't fit the layout (any more), the sections that may be
/// deleted
async fn deletable(
    pool: &PgPool,
    project_id: Uuid,
    layout: &TemplateLayout,
    section: &project_sections::StoredSection,
) -> Result<bool, DbError> {
    let parent_view = match section.parent_id {
        Some(parent_id) => Some(
            project_sections::get(pool, project_id, parent_id)
                .await?
                .view,
        ),
        None => None,
    };
    let placement = match (&section.slot, &parent_view) {
        (None, _) => return Ok(true),
        (Some(slot), None) => Placement::Root { slot },
        (Some(slot), Some(parent_view)) => Placement::Sub { parent_view, slot },
    };
    Ok(values::orphaned(layout, &section.view, placement))
}

/// DELETE /api/projects/<project_id>/sections/<section_id>
/// Deletes a child (or a section that doesn't fit the layout any more) with its subtree and the
/// files of its documents.
#[delete("/api/projects/<_>/sections/<section_id>")]
pub async fn delete_section(
    section_id: &str,
    pool: &State<PgPool>,
    settings: &State<Settings>,
    websocket_manager: &State<Arc<WebsocketManager>>,
    auth: AuthorizedProject,
) -> ViewsResult<()> {
    let pool = pool.inner();
    let section_id = Uuid::parse_str(section_id).map_err(ApiError::from)?;
    let layout = project_sections::layout_for(pool, auth.id).await?;
    let section = project_sections::get(pool, auth.id, section_id).await?;
    if !deletable(pool, auth.id, &layout, &section).await? {
        return Err(conflict(
            "sections required by the template can't be deleted",
        ));
    }

    let mut tx = pool.begin().await.map_err(DbError::from)?;
    let docs = project_sections::delete_subtree(&mut tx, auth.id, section_id).await?;
    tx.commit().await.map_err(DbError::from)?;
    delete_docs(settings, websocket_manager, &docs).await;
    Ok(().into())
}

/// Closes and deletes the files of the documents of deleted sections
pub async fn delete_docs(settings: &Settings, websocket_manager: &WebsocketManager, docs: &[Uuid]) {
    for doc in docs {
        websocket_manager.evict_document(doc);
        if let Err(e) = section_content::delete(settings, *doc).await {
            warn!("Couldn't delete the file of document {doc}: {e}");
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum MoveTarget {
    /// Directly after this child, below its parent
    After(Uuid),
    /// First child of this section
    ChildOf(Uuid),
}

/// PUT /api/projects/<project_id>/sections/<section_id>/move
/// Body `{"after": id}` or `{"child_of": id}`. The new parent must accept the section's view.
#[put("/api/projects/<_>/sections/<section_id>/move", data = "<target>")]
pub async fn move_section(
    section_id: &str,
    target: Json<MoveTarget>,
    pool: &State<PgPool>,
    auth: AuthorizedProject,
) -> ViewsResult<()> {
    let pool = pool.inner();
    let section_id = Uuid::parse_str(section_id).map_err(ApiError::from)?;
    let layout = project_sections::layout_for(pool, auth.id).await?;
    let section = project_sections::get(pool, auth.id, section_id).await?;
    if !section.is_child() {
        return Err(conflict("only added sections can be moved"));
    }
    let parent_id = match &*target {
        MoveTarget::After(after) => project_sections::get(pool, auth.id, *after)
            .await?
            .parent_id
            .ok_or_else(|| conflict("sections can only be moved next to children"))?,
        MoveTarget::ChildOf(parent_id) => *parent_id,
    };
    let parent = project_sections::get(pool, auth.id, parent_id).await?;
    let accepted = layout
        .view(&parent.view)
        .is_some_and(|view| view.addable_views.contains(&section.view));
    if !accepted {
        return Err(bad_request(format!(
            "`{}` can't be moved into `{}`",
            section.view, parent.view
        )));
    }

    let mut tx = pool.begin().await.map_err(DbError::from)?;
    match target.into_inner() {
        MoveTarget::After(after) => {
            project_sections::move_after(&mut tx, auth.id, section_id, after).await?
        }
        MoveTarget::ChildOf(parent_id) => {
            project_sections::move_child_of(&mut tx, auth.id, section_id, parent_id).await?
        }
    }
    tx.commit().await.map_err(DbError::from)?;
    Ok(().into())
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::db::repositories::{templates, users};
    use crate::session::session_storage::SessionStorage;
    use crate::templates_editor::legacy_template::*;
    use argon2::password_hash::SaltString;
    use argon2::password_hash::rand_core::OsRng;
    use argon2::{Argon2, PasswordHasher};
    use rocket::http::ContentType;
    use rocket::local::asynchronous::Client;
    use rocket_dyn_templates::Template;
    use serde_json::{Value, json};

    struct World {
        client: Client,
        pool: PgPool,
        settings: Settings,
        project: Uuid,
        team: Uuid,
    }

    async fn world(pool: PgPool) -> World {
        let settings = Settings {
            data_path: std::env::temp_dir()
                .join(format!("vb-views-test-{}", Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
            ..crate::projects::api::get::integration_tests::dummy_settings()
        };
        let team = users::ensure_default_team(&pool).await.unwrap();
        let hash = Argon2::default()
            .hash_password(b"correct horse", &SaltString::generate(&mut OsRng))
            .unwrap()
            .to_string();
        users::insert(&pool, "editor@example.com", "Editor", &hash, team)
            .await
            .unwrap();
        let project = Uuid::new_v4();
        projects::insert(&pool, project, "Book", None, None, None, team)
            .await
            .unwrap();

        let figment = rocket::Config::figment().select(rocket::Config::DEBUG_PROFILE);
        let rocket = rocket::custom(figment)
            .manage(pool.clone())
            .manage(settings.clone())
            .manage(Arc::new(WebsocketManager::new(
                pool.clone(),
                Arc::new(settings.clone()),
            )))
            .manage(SessionStorage::new())
            .attach(Template::fairing())
            .register("/api", catchers![crate::permissions::api_error_catcher])
            .mount(
                "/",
                routes![
                    crate::session::login::login_page,
                    crate::session::login::process_login_form,
                    get_layout,
                    get_tree,
                    get_section,
                    patch_sections,
                    add_child,
                    delete_section,
                    move_section,
                ],
            );
        let client = Client::tracked(rocket).await.unwrap();
        {
            let response = client
                .post("/login")
                .header(ContentType::Form)
                .body("email=editor%40example.com&password=correct+horse")
                .dispatch()
                .await;
            assert_eq!(response.status(), Status::SeeOther);
        }
        World {
            client,
            pool,
            settings,
            project,
            team,
        }
    }

    impl World {
        async fn json(
            &self,
            response: rocket::local::asynchronous::LocalResponse<'_>,
        ) -> (Status, Value) {
            let status = response.status();
            (status, response.into_json().await.unwrap_or(Value::Null))
        }

        async fn get(&self, path: &str) -> (Status, Value) {
            let response = self
                .client
                .get(format!("/api/projects/{}{path}", self.project))
                .dispatch()
                .await;
            self.json(response).await
        }

        async fn send(
            &self,
            method: rocket::http::Method,
            path: &str,
            body: Value,
        ) -> (Status, Value) {
            let response = self
                .client
                .req(method, format!("/api/projects/{}{path}", self.project))
                .header(ContentType::JSON)
                .body(body.to_string())
                .dispatch()
                .await;
            self.json(response).await
        }

        async fn tree(&self) -> Value {
            let (status, tree) = self.get("/tree").await;
            assert_eq!(status, Status::Ok, "{tree}");
            tree["data"].clone()
        }

        async fn root(&self, view: &str) -> Value {
            self.tree()
                .await
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["view"] == view)
                .unwrap()
                .clone()
        }

        async fn add(&self, parent: &Value, view: &str) -> (Status, Value) {
            self.send(
                rocket::http::Method::Post,
                &format!("/sections/{}/children", parent["id"].as_str().unwrap()),
                json!({"view": view}),
            )
            .await
        }
    }

    #[sqlx::test]
    async fn edits_the_tree_and_values(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        let tree = w.tree().await;
        let views: Vec<&str> = tree
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["view"].as_str().unwrap())
            .collect();
        assert_eq!(views, ["metadata", "settings", "contents"]);
        let contents = w.root(CONTENTS_VIEW).await;
        let metadata = w.root(METADATA_VIEW).await;

        // only addable views can be added
        let (status, _) = w.add(&contents, METADATA_VIEW).await;
        assert_eq!(status, Status::BadRequest);
        let (status, first) = w.add(&contents, SECTION_VIEW).await;
        assert_eq!(status, Status::Ok);
        let first = first["data"].clone();
        assert_eq!(first["title"], "Section");
        let (_, second) = w.add(&contents, SECTION_VIEW).await;
        let second = second["data"].clone();
        let first_id = first["id"].as_str().unwrap();
        let second_id = second["id"].as_str().unwrap();

        // invalid values are rejected per field, nothing is written
        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({
                    first_id: {
                        "title": {"type": "text", "value": "Chapter 1"},
                        "content": {"type": "yrs", "value": Uuid::new_v4()},
                        "language": {"type": "int", "value": 1}
                    }
                }),
            )
            .await;
        assert_eq!(status, Status::UnprocessableEntity);
        let errors = &body["errors"][first_id];
        assert!(errors["content"].is_string() && errors["language"].is_string());
        assert!(errors["title"].is_null());

        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({
                    first_id: {"title": {"type": "text", "value": "Chapter 1"}},
                    metadata["id"].as_str().unwrap(): {"title": {"type": "text", "value": "My book"}}
                }),
            )
            .await;
        assert_eq!(status, Status::Ok, "{body}");
        assert_eq!(
            projects::get_title(&w.pool, w.project).await.unwrap(),
            "My book"
        );
        let (_, section) = w.get(&format!("/sections/{first_id}")).await;
        assert_eq!(section["data"]["values"]["title"]["value"], "Chapter 1");
        assert!(section["data"]["values"]["content"]["value"].is_string());

        // removing a value
        let (status, _) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({first_id: {"title": null}}),
            )
            .await;
        assert_eq!(status, Status::Ok);
        let (_, section) = w.get(&format!("/sections/{first_id}")).await;
        assert!(section["data"]["values"]["title"].is_null());

        // moves: into a section that accepts the view, but not into its own subtree
        let (status, _) = w
            .send(
                rocket::http::Method::Put,
                &format!("/sections/{first_id}/move"),
                json!({"child_of": second_id}),
            )
            .await;
        assert_eq!(status, Status::Ok);
        let (status, _) = w
            .send(
                rocket::http::Method::Put,
                &format!("/sections/{second_id}/move"),
                json!({"child_of": first_id}),
            )
            .await;
        assert_eq!(status, Status::Conflict);
        let (status, _) = w
            .send(
                rocket::http::Method::Put,
                &format!("/sections/{first_id}/move"),
                json!({"child_of": metadata["id"]}),
            )
            .await;
        assert_eq!(status, Status::BadRequest);
        let contents = w.root(CONTENTS_VIEW).await;
        assert_eq!(contents["children"][0]["children"][0]["id"], first_id);

        // deleting removes the subtree and the document files, roots can't be deleted
        let doc = section["data"]["values"]["content"]["value"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        section_content::write(&w.settings, doc, b"state")
            .await
            .unwrap();
        let (status, _) = w
            .send(
                rocket::http::Method::Delete,
                &format!("/sections/{second_id}"),
                Value::Null,
            )
            .await;
        assert_eq!(status, Status::Ok);
        assert!(
            section_content::read(&w.settings, doc)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            w.root(CONTENTS_VIEW).await["children"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let (status, _) = w
            .send(
                rocket::http::Method::Delete,
                &format!("/sections/{}", metadata["id"].as_str().unwrap()),
                Value::Null,
            )
            .await;
        assert_eq!(status, Status::Conflict);
        let _ = std::fs::remove_dir_all(&w.settings.data_path);
        Ok(())
    }

    #[sqlx::test]
    async fn switching_the_template_keeps_the_old_sections(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        let metadata = w.root(METADATA_VIEW).await;
        let (status, _) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({metadata["id"].as_str().unwrap(): {"series": {"type": "text", "value": "Kept"}}}),
            )
            .await;
        assert_eq!(status, Status::Ok);

        let template = templates::insert(&w.pool, w.team, "Article", "")
            .await
            .unwrap();
        let layout: TemplateLayout = serde_json::from_value(json!({
            "root_views": ["article"],
            "views": [{"name": "article", "label": "Article", "fields": [
                {"name": "headline", "type": "text", "role": "title"},
                {"name": "body", "type": "block_editor", "role": "content"}
            ]}]
        }))
        .unwrap();
        templates::set_layout(&w.pool, template, &layout)
            .await
            .unwrap();
        projects::update_template(&w.pool, w.project, Some(template))
            .await
            .unwrap();

        let tree = w.tree().await;
        let nodes = tree.as_array().unwrap();
        assert_eq!(nodes[0]["view"], "article");
        assert_eq!(nodes[0]["orphaned"], false);
        assert!(nodes[1..].iter().all(|node| node["orphaned"] == true));
        let (_, layout_body) = w.get("/layout").await;
        assert_eq!(layout_body["data"]["template_id"], template.to_string());
        // values of orphaned sections are hidden, but kept
        let (_, section) = w
            .get(&format!("/sections/{}", metadata["id"].as_str().unwrap()))
            .await;
        assert_eq!(section["data"]["values"], json!({}));

        projects::update_template(&w.pool, w.project, None)
            .await
            .unwrap();
        let (_, section) = w
            .get(&format!("/sections/{}", metadata["id"].as_str().unwrap()))
            .await;
        assert_eq!(section["data"]["values"]["series"]["value"], "Kept");
        let tree = w.tree().await;
        let article = tree
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["view"] == "article")
            .unwrap();
        assert_eq!(article["orphaned"], true);
        Ok(())
    }
}
