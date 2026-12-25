//! Generic API for the content of v2 projects: the structure and fields of a project are defined
//! by the layout of its template (see [`crate::templates_editor::template::TemplateLayout`]), the
//! values are stored in `project_sections`.

use crate::db::repositories::persons as persons_repo;
use crate::db::repositories::{DbError, project_sections, projects};
use crate::db::section_content;
use crate::import::processing::custom_field_rows;
use crate::permissions::AuthorizedProject;
use crate::projects::collab::{CollabConn, CollabManager, SectionChange, ServerMsg};
use crate::projects::websocket::WebsocketManager;
use crate::settings::Settings;
use crate::storage::project_storage::current::PersonUuidOrString;
use crate::templates_editor::template::{
    FieldRole, FieldType, FieldValue, FieldValueKind, FieldValues, ProjectViews, Section,
    TemplateLayout, View,
};
use crate::templates_editor::values::{self, Placement};
use crate::utils::api_helpers::{APIResult, ApiError, ApiErrorType};
use rocket::State;
use rocket::serde::json::Json;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;
use vb_exchange::projects::Person;

/// Validation errors of a patch, by section id and field name, answered as
/// [`ApiErrorType::InvalidValues`]
pub type FieldErrors = BTreeMap<Uuid, BTreeMap<String, String>>;

#[derive(Serialize, Debug)]
pub struct ProjectLayout {
    pub template_id: Option<Uuid>,
    pub layout: TemplateLayout,
}

/// GET /api/projects/<project_id>/layout
#[get("/api/projects/<_>/layout")]
pub async fn get_layout(pool: &State<PgPool>, auth: AuthorizedProject) -> APIResult<ProjectLayout> {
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
        title: values::section_title(layout, section),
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

/// GET /api/projects/<project_id>/tree
/// Creates missing sections required by the layout first (see `values::reconcile`); the other
/// connected editors (see `projects::collab`) are told what was added.
#[get("/api/projects/<_>/tree")]
pub async fn get_tree(
    pool: &State<PgPool>,
    collab: &State<Arc<CollabManager>>,
    conn: CollabConn,
    auth: AuthorizedProject,
) -> APIResult<Vec<TreeNode>> {
    let (layout, tree) = collab.reconcile(pool.inner(), auth.id, conn.0).await?;
    Ok(tree_nodes(&layout, &tree).into())
}

#[derive(Serialize, Debug)]
pub struct SectionValues {
    pub id: Uuid,
    pub view: String,
    pub parent_id: Option<Uuid>,
    /// Only the values that fit the view's fields (see `values::compatible_values`)
    pub values: FieldValues,
    /// The top level values that don't fit the view's fields (any more), e.g. after a field was
    /// removed from the layout. Kept until the user resolves them, see [`resolve_orphaned_value`].
    pub orphaned_values: FieldValues,
    /// The persons referenced by id in `values` if requested with `expand=persons`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persons: Option<HashMap<Uuid, Person>>,
}

impl SectionValues {
    /// Splits `values` into the ones the editor shows and the orphaned ones of the section's view
    fn new(
        layout: &TemplateLayout,
        row: project_sections::StoredSection,
        values: FieldValues,
    ) -> Self {
        let (values, orphaned_values) = match layout.view(&row.view) {
            Some(view) => values::split_values(&view.fields, values),
            // a view that isn't in the layout any more: nothing fits, the editor lists them
            None => (FieldValues::default(), values),
        };
        SectionValues {
            id: row.id,
            view: row.view,
            parent_id: row.parent_id,
            values,
            orphaned_values,
            persons: None,
        }
    }
}

/// GET /api/projects/<project_id>/sections/<section_id>?expand=persons
#[get("/api/projects/<_>/sections/<section_id>?<expand>")]
pub async fn get_section(
    section_id: &str,
    expand: Option<&str>,
    pool: &State<PgPool>,
    auth: AuthorizedProject,
) -> APIResult<SectionValues> {
    let pool = pool.inner();
    let section_id = Uuid::parse_str(section_id)?;
    let (layout, mut row) = tokio::try_join!(
        project_sections::layout_for(pool, auth.id),
        project_sections::get(pool, auth.id, section_id),
    )?;
    let values = std::mem::take(&mut row.values);
    let mut section = SectionValues::new(&layout, row, values);
    if expand.is_some_and(|expand| expand.split(',').any(|e| e == "persons")) {
        let ids = project_sections::person_ids(&section.values);
        section.persons = Some(persons_repo::get_many(pool, auth.id, &ids).await?);
    }
    Ok(section.into())
}

/// Body of the patch route: values by section id and field name, `null` removes the value
pub type SectionsPatch = HashMap<Uuid, HashMap<String, Option<FieldValue>>>;

/// A checked patch of one section
struct SectionWrite<'a> {
    id: Uuid,
    view: &'a View,
    /// The written top level fields: the patched ones and those values were moved aside to
    fields: Vec<String>,
    write: values::ClientWrite,
    /// The values before the write
    stored: FieldValues,
}

/// PATCH /api/projects/<project_id>/sections
/// Sets (or with `null` removes) values of fields of several sections in one transaction. Every
/// value is validated against its field first; if one is invalid, nothing is written and the
/// errors are answered by section and field ([`FieldErrors`]). Uploaded files no value references
/// any more are deleted.
///
/// Fields written (patched, or a value moved aside to) that are locked by another connection than
/// the request's [`CollabConn`] (see `projects::collab`) reject the whole patch with
/// [`ApiErrorType::FieldsLocked`], before invalid values do. The written values are published to
/// the connected editors.
#[patch("/api/projects/<_>/sections", data = "<patch>")]
pub async fn patch_sections(
    patch: Json<SectionsPatch>,
    pool: &State<PgPool>,
    settings: &State<Settings>,
    collab: &State<Arc<CollabManager>>,
    conn: CollabConn,
    auth: AuthorizedProject,
) -> APIResult<HashMap<Uuid, FieldValues>> {
    let pool = pool.inner();
    let project_id = auth.id;
    let patch = patch.into_inner();
    let ids: Vec<Uuid> = patch.keys().copied().collect();
    // the values are merged with the stored ones (see `values::apply_client_values`) and written
    // as whole top level values, so nothing may change them in between, e.g. a reconcile adding a
    // document to a group
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    project_sections::lock_project(&mut tx, project_id).await?;
    let ticket = collab.ticket(project_id, conn.0);
    let layout = project_sections::layout_for(&mut *tx, project_id).await?;
    let rows = project_sections::get_many(&mut *tx, project_id, &ids).await?;
    let mut rows: HashMap<Uuid, project_sections::StoredSection> =
        rows.into_iter().map(|row| (row.id, row)).collect();

    let mut errors = FieldErrors::new();
    let mut writes = Vec::new();
    // the patched fields of the sections with invalid values, which aren't written
    let mut invalid: Vec<(Uuid, Vec<String>)> = Vec::new();
    let mut persons = Vec::new();
    let uploads = settings.project_uploads_dir(project_id);
    for (section_id, fields) in patch {
        let row = rows
            .remove(&section_id)
            .ok_or(DbError::NotFound("section"))?;
        let Some(view) = layout.view(&row.view) else {
            return Err(ApiErrorType::Conflict(
                "the section doesn't fit the template any more".into(),
            )
            .into());
        };
        let mut names: Vec<String> = fields.keys().cloned().collect();
        let write = match values::apply_client_values(view, &row.values, fields) {
            Ok(write) => write,
            Err(section_errors) => {
                errors.insert(section_id, section_errors);
                invalid.push((section_id, names));
                continue;
            }
        };
        for name in write.set.0.keys().chain(&write.remove) {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        // only references the client added are checked: the written values also hold stored
        // ones the client can't change (moved aside or kept in groups), which may reference a
        // file or person that is gone and must not make the field unsaveable
        let stored = values::collect_refs(&row.values);
        let refs = values::collect_refs(&write.set);
        persons.extend(
            refs.persons
                .into_iter()
                .map(|(id, _)| id)
                .filter(|id| !stored.persons.iter().any(|(stored, _)| stored == id)),
        );
        for (file, path) in refs.files {
            if stored.files.iter().any(|(stored, _)| *stored == file) {
                continue;
            }
            if !tokio::fs::try_exists(uploads.join(file.to_string()))
                .await
                .unwrap_or(false)
            {
                errors.entry(section_id).or_default().insert(
                    path.split('.').next().unwrap_or(&path).to_string(),
                    format!("unknown upload {file}"),
                );
            }
        }
        writes.push(SectionWrite {
            id: section_id,
            view,
            fields: names,
            write,
            stored: row.values,
        });
    }
    // also the fields of the invalid values: the client learns they are locked before it
    // corrects them
    let checked = writes
        .iter()
        .map(|write| (write.id, &write.fields))
        .chain(invalid.iter().map(|(id, fields)| (*id, fields)));
    collab.check_writable(
        project_id,
        conn.0,
        checked.flat_map(|(section_id, fields)| {
            fields.iter().map(move |field| (section_id, field.as_str()))
        }),
        Instant::now(),
    )?;
    if !errors.is_empty() {
        return Err(ApiError::invalid_values(errors));
    }
    persons.sort();
    persons.dedup();
    let links: Vec<PersonUuidOrString> = persons
        .into_iter()
        .map(PersonUuidOrString::PersonUuid)
        .collect();
    crate::persons::ensure_linkable(&mut *tx, project_id, &links, "person").await?;

    let mut result = HashMap::new();
    let mut changed = Vec::new();
    let mut removed_files = Vec::new();
    for SectionWrite {
        id,
        view,
        fields,
        write,
        stored,
    } in writes
    {
        let values = project_sections::write_values(
            &mut tx,
            project_id,
            id,
            &write.set,
            &write.remove,
            &layout,
        )
        .await?;
        removed_files.extend(values::removed_files(&stored, &values));
        changed.push(SectionChange::new(
            id,
            Some(&view.fields),
            fields.into_iter().map(|field| {
                let value = values.0.get(&field).cloned();
                (field, value)
            }),
        ));
        // answer with what the editor shows, like `get_section`
        result.insert(id, values::split_values(&view.fields, values).0);
    }
    let removed_files =
        project_sections::unreferenced_files(&mut *tx, project_id, &removed_files).await?;
    tx.commit().await.map_err(DbError::from)?;
    ticket.publish_values(pool, changed);
    delete_uploads(settings, project_id, &removed_files).await;
    crate::db::repositories::folders::touch_project_last_interaction(pool, project_id).await?;
    Ok(result.into())
}

/// What to do with a value that doesn't fit its section's view (any more)
#[derive(Deserialize, Debug)]
#[serde(rename_all = "snake_case", tag = "action")]
pub enum OrphanedValueAction {
    /// Delete the value (and the document of a block editor value)
    Delete,
    /// Append it as row `{key: name of the value, value: the value as text}` to the field with the
    /// [`FieldRole::CustomFields`] role of the section's view
    CustomField,
    /// Move it to the field `field` of the section's view, which must hold the same kind of value
    MoveTo { field: String },
}

/// POST /api/projects/<project_id>/sections/<section_id>/orphaned_values/<key>
/// Resolves a value of the section that doesn't fit its view (see `orphaned_values` of
/// [`get_section`]). Returns the section like [`get_section`].
#[post(
    "/api/projects/<_>/sections/<section_id>/orphaned_values/<key>",
    data = "<action>"
)]
#[allow(clippy::too_many_arguments)]
pub async fn resolve_orphaned_value(
    section_id: &str,
    key: &str,
    action: Json<OrphanedValueAction>,
    pool: &State<PgPool>,
    settings: &State<Settings>,
    websocket_manager: &State<Arc<WebsocketManager>>,
    collab: &State<Arc<CollabManager>>,
    conn: CollabConn,
    auth: AuthorizedProject,
) -> APIResult<SectionValues> {
    let pool = pool.inner();
    let project_id = auth.id;
    let section_id = Uuid::parse_str(section_id)?;
    // like `patch_sections`: the stored values must not change until they are written
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    project_sections::lock_project(&mut tx, project_id).await?;
    let ticket = collab.ticket(project_id, conn.0);
    let layout = project_sections::layout_for(&mut *tx, project_id).await?;
    let row = project_sections::get(&mut *tx, project_id, section_id).await?;
    let view = layout.view(&row.view).ok_or_else(|| {
        ApiError::from(ApiErrorType::Conflict(
            "the section doesn't fit the template any more".into(),
        ))
    })?;
    let value = row
        .values
        .0
        .get(key)
        .filter(|value| {
            values::find_field(&view.fields, key)
                .is_none_or(|field| !values::fits(&field.field_type, value))
        })
        .cloned()
        .ok_or(DbError::NotFound("orphaned value"))?;
    let docs: Vec<Uuid> = values::collect_refs(&FieldValues(HashMap::from([(
        key.to_string(),
        value.clone(),
    )])))
    .docs
    .into_iter()
    .map(|(doc, _)| doc)
    .collect();

    let mut write = values::ClientWrite::default();
    // the resolved value is removed, unless it is replaced by the action
    let mut remove_key = true;
    let deleted = matches!(*action, OrphanedValueAction::Delete);
    match action.into_inner() {
        OrphanedValueAction::Delete => {}
        OrphanedValueAction::CustomField => {
            if !docs.is_empty() {
                return Err(ApiErrorType::Conflict(
                    "a document can't become a custom field, move it to a block editor instead"
                        .into(),
                )
                .into());
            }
            let field = view
                .fields
                .iter()
                .find(|field| field.role == Some(FieldRole::CustomFields))
                .ok_or_else(|| {
                    ApiError::from(ApiErrorType::Conflict(
                        "the view has no field for custom fields".into(),
                    ))
                })?;
            let mut stored = row.values.clone();
            // the role makes the field a list
            let mut rows = match stored.0.get(&field.name) {
                // the stored value is the resolved one, it becomes the only row
                _ if key == field.name => {
                    remove_key = false;
                    stored.0.remove(key);
                    vec![]
                }
                Some(FieldValue::List(rows)) => rows.clone(),
                // a value of another type is moved aside by `apply_client_values`
                _ => vec![],
            };
            let json = serde_json::to_value(&value)
                .ok()
                .and_then(|json| json.get("value").cloned())
                .unwrap_or_default();
            rows.extend(custom_field_rows(HashMap::from([(key.to_string(), json)])));
            // like a client write: validated (e.g. `max_rows`) and sanitized
            write = values::apply_client_values(
                view,
                &stored,
                [(field.name.clone(), Some(FieldValue::List(rows)))],
            )
            .map_err(ApiError::invalid_values)?;
        }
        OrphanedValueAction::MoveTo { field } => {
            let target = values::find_field(&view.fields, &field).ok_or_else(|| {
                ApiError::from(ApiErrorType::BadRequest(format!("unknown field `{field}`")))
            })?;
            if !values::fits(&target.field_type, &value) {
                return Err(ApiErrorType::BadRequest(format!(
                    "`{field}` doesn't hold values of type `{}`",
                    FieldValueKind::from(&value)
                ))
                .into());
            }
            if matches!(target.field_type, FieldType::BlockEditor) || !docs.is_empty() {
                return Err(ApiErrorType::Conflict(
                    "block editors have their own document, a document can't be moved into one"
                        .into(),
                )
                .into());
            }
            // like a client write: an incompatible value of the target is moved aside, a field
            // group keeps its documents and the values the editor can't show
            write = values::apply_client_values(view, &row.values, [(field, Some(value))])
                .map_err(ApiError::invalid_values)?;
        }
    }
    if remove_key {
        write.set.0.remove(key);
        write.remove.push(key.to_string());
    }
    // the written fields, which another connection may be editing, like in `patch_sections`
    let fields: Vec<String> = write.set.0.keys().chain(&write.remove).cloned().collect();
    collab.check_writable(
        project_id,
        conn.0,
        fields.iter().map(|field| (section_id, field.as_str())),
        Instant::now(),
    )?;

    let values = project_sections::write_values(
        &mut tx,
        project_id,
        section_id,
        &write.set,
        &write.remove,
        &layout,
    )
    .await?;
    let removed_files = values::removed_files(&row.values, &values);
    let removed_files =
        project_sections::unreferenced_files(&mut *tx, project_id, &removed_files).await?;
    tx.commit().await.map_err(DbError::from)?;
    let changed = SectionChange::new(
        section_id,
        Some(&view.fields),
        fields.into_iter().map(|field| {
            let value = values.0.get(&field).cloned();
            (field, value)
        }),
    );
    ticket.publish_values(pool, vec![changed]);
    let section = SectionValues::new(&layout, row, values);
    // a deleted block editor value takes its document with it, a deleted upload its file
    if deleted {
        delete_docs(settings, websocket_manager, &docs).await;
    }
    delete_uploads(settings, project_id, &removed_files).await;

    Ok(section.into())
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
    collab: &State<Arc<CollabManager>>,
    conn: CollabConn,
    auth: AuthorizedProject,
) -> APIResult<TreeNode> {
    let pool = pool.inner();
    let parent_id = Uuid::parse_str(parent_id)?;
    let layout = project_sections::layout_for(pool, auth.id).await?;
    let parent = project_sections::get(pool, auth.id, parent_id).await?;
    if !layout.accepts_child(&parent.view, &child.view) {
        return Err(ApiErrorType::BadRequest(format!(
            "`{}` can't be added to `{}`",
            child.view, parent.view
        ))
        .into());
    }
    let section = values::instantiate(&layout, &child.view).ok_or_else(|| {
        ApiError::from(ApiErrorType::BadRequest(format!(
            "unknown view `{}`",
            child.view
        )))
    })?;

    let mut tx = pool.begin().await.map_err(DbError::from)?;
    project_sections::add_child(&mut tx, auth.id, parent_id, child.after, &section).await?;
    tx.commit().await.map_err(DbError::from)?;
    collab.publish(auth.id, conn.0, ServerMsg::TreeChanged);
    Ok(node(&layout, &section, None, false).into())
}

/// Whether the section may be deleted: a child, or a section that doesn't fit the layout (any
/// more) itself or below an ancestor that doesn't (like `orphaned` of [`TreeNode`])
async fn deletable(
    conn: &mut PgConnection,
    project_id: Uuid,
    layout: &TemplateLayout,
    section: project_sections::StoredSection,
) -> Result<bool, DbError> {
    // a child may always be deleted, a section below one only if it doesn't fit (sub sections
    // of a child are required by its view)
    if section.slot.is_none() {
        return Ok(true);
    }
    let mut section = section;
    loop {
        let parent = match section.parent_id {
            Some(parent_id) => Some(project_sections::get(&mut *conn, project_id, parent_id).await?),
            None => None,
        };
        let placement = Placement::of(
            section.slot.as_deref(),
            parent.as_ref().map(|parent| parent.view.as_str()),
        );
        if values::orphaned(layout, &section.view, placement) {
            return Ok(true);
        }
        match parent {
            Some(parent) => section = parent,
            None => return Ok(false),
        }
    }
}

/// DELETE /api/projects/<project_id>/sections/<section_id>
/// Deletes a child (or a section that doesn't fit the layout any more) with its subtree, the
/// files of its documents and the uploaded files nothing else references.
#[delete("/api/projects/<_>/sections/<section_id>")]
pub async fn delete_section(
    section_id: &str,
    pool: &State<PgPool>,
    settings: &State<Settings>,
    websocket_manager: &State<Arc<WebsocketManager>>,
    collab: &State<Arc<CollabManager>>,
    conn: CollabConn,
    auth: AuthorizedProject,
) -> APIResult<()> {
    let pool = pool.inner();
    let section_id = Uuid::parse_str(section_id)?;
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    // neither may the template change between the check and the delete, nor a patch add a
    // reference to a file between checking and deleting it
    project_sections::lock_project(&mut tx, auth.id).await?;
    let layout = project_sections::layout_for(&mut *tx, auth.id).await?;
    let section = project_sections::get(&mut *tx, auth.id, section_id).await?;
    if !deletable(&mut tx, auth.id, &layout, section).await? {
        return Err(ApiErrorType::Conflict(
            "sections required by the template can't be deleted".into(),
        )
        .into());
    }
    let deleted = project_sections::delete_subtree(&mut tx, auth.id, section_id).await?;
    let files = project_sections::unreferenced_files(&mut *tx, auth.id, &deleted.files).await?;
    tx.commit().await.map_err(DbError::from)?;
    collab.release(auth.id, Some(&deleted.sections));
    collab.publish(
        auth.id,
        conn.0,
        ServerMsg::SectionDeleted {
            section_ids: deleted.sections,
        },
    );
    delete_docs(settings, websocket_manager, &deleted.docs).await;
    delete_uploads(settings, auth.id, &files).await;
    Ok(().into())
}

/// Deletes uploaded files of the project whose last reference was removed (see
/// [`project_sections::unreferenced_files`])
pub async fn delete_uploads(settings: &Settings, project_id: Uuid, files: &[Uuid]) {
    let dir = settings.project_uploads_dir(project_id);
    for file in files {
        if let Err(e) = tokio::fs::remove_file(dir.join(file.to_string())).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!("Couldn't delete the uploaded file {file} of project {project_id}: {e}");
        }
    }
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
    collab: &State<Arc<CollabManager>>,
    conn: CollabConn,
    auth: AuthorizedProject,
) -> APIResult<()> {
    let pool = pool.inner();
    let section_id = Uuid::parse_str(section_id)?;
    // the parent checked must be the one the section is moved into
    let mut tx = pool.begin().await.map_err(DbError::from)?;
    project_sections::lock_project(&mut tx, auth.id).await?;
    let layout = project_sections::layout_for(&mut *tx, auth.id).await?;
    let section = project_sections::get(&mut *tx, auth.id, section_id).await?;
    if section.slot.is_some() {
        return Err(ApiErrorType::Conflict("only added sections can be moved".into()).into());
    }
    let parent_id = match *target {
        MoveTarget::After(after) => {
            let after = project_sections::get(&mut *tx, auth.id, after).await?;
            match (after.parent_id, after.slot) {
                (Some(parent_id), None) => parent_id,
                _ => {
                    return Err(ApiErrorType::Conflict(
                        "sections can only be moved next to children".into(),
                    )
                    .into());
                }
            }
        }
        MoveTarget::ChildOf(parent_id) => parent_id,
    };
    let parent = project_sections::get(&mut *tx, auth.id, parent_id).await?;
    if !layout.accepts_child(&parent.view, &section.view) {
        return Err(ApiErrorType::BadRequest(format!(
            "`{}` can't be moved into `{}`",
            section.view, parent.view
        ))
        .into());
    }

    match target.into_inner() {
        MoveTarget::After(after) => {
            project_sections::move_after(&mut tx, auth.id, section_id, parent_id, after).await?
        }
        MoveTarget::ChildOf(parent_id) => {
            project_sections::move_child_of(&mut tx, auth.id, section_id, parent_id).await?
        }
    }
    tx.commit().await.map_err(DbError::from)?;
    collab.publish(auth.id, conn.0, ServerMsg::TreeChanged);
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
    use rocket::http::{ContentType, Status};
    use rocket::local::asynchronous::Client;
    use rocket_dyn_templates::Template;
    use serde_json::{Value, json};

    struct World {
        client: Client,
        pool: PgPool,
        settings: Settings,
        project: Uuid,
        team: Uuid,
        /// The logged in user
        user: Uuid,
        collab: Arc<CollabManager>,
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
        let user = users::insert(&pool, "editor@example.com", "Editor", &hash, team)
            .await
            .unwrap()
            .id;
        let collab = Arc::new(CollabManager::default());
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
            .manage(collab.clone())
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
                    resolve_orphaned_value,
                    crate::projects::api::upload_to_project,
                    crate::projects::api::get_project_upload,
                    crate::projects::api::delete_project_upload,
                    crate::projects::api::bibliography::get_bibliography_tree,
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
            user,
            collab,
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
        let errors = &body["error"]["InvalidValues"][first_id];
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
        // values of sections whose view is gone fit no field, but are kept
        let (_, section) = w
            .get(&format!("/sections/{}", metadata["id"].as_str().unwrap()))
            .await;
        assert_eq!(section["data"]["values"], json!({}));
        assert_eq!(section["data"]["orphaned_values"]["series"]["value"], "Kept");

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

    #[sqlx::test]
    async fn uploads_are_limited_to_the_project_team(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        let other_team: Uuid =
            sqlx::query_scalar("INSERT INTO teams (name) VALUES ('Other') RETURNING id")
                .fetch_one(&w.pool)
                .await?;
        let foreign = Uuid::new_v4();
        projects::insert(&w.pool, foreign, "Foreign", None, None, None, other_team)
            .await
            .unwrap();
        let file = Uuid::new_v4().to_string();
        for project in [w.project, foreign] {
            let dir = w.settings.project_uploads_dir(project);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(&file), b"image").unwrap();
        }
        let url = |project: Uuid, file: &str| format!("/api/projects/{project}/uploads/{file}");

        let own = w.client.get(url(w.project, &file)).dispatch().await;
        assert_eq!(own.status(), Status::Ok);
        for response in [
            w.client.get(url(foreign, &file)).dispatch().await,
            w.client.delete(url(foreign, &file)).dispatch().await,
            w.client
                .post(format!("/api/projects/{foreign}/uploads"))
                .header(ContentType::FormData)
                .dispatch()
                .await,
        ] {
            assert_eq!(response.status(), Status::NotFound);
        }
        assert!(w.settings.project_uploads_dir(foreign).join(&file).exists());
        // the same for other routes taking the project id elsewhere
        let own = w
            .client
            .get(format!("/api/project/{}/bibliography", w.project))
            .dispatch()
            .await;
        assert_eq!(own.status(), Status::Ok);
        let response = w
            .client
            .get(format!("/api/project/{foreign}/bibliography"))
            .dispatch()
            .await;
        assert_eq!(response.status(), Status::NotFound);

        // only plain file names of the project's own upload directory
        let escape = w
            .client
            .get(url(w.project, "..%2F..%2Fsecret"))
            .dispatch()
            .await;
        assert_eq!(escape.status(), Status::NotFound);
        let _ = std::fs::remove_dir_all(&w.settings.data_path);
        Ok(())
    }

    /// Sets the layout of a new template of the test team as the project's template
    async fn use_layout(w: &World, layout: serde_json::Value) -> Uuid {
        let template = templates::insert(&w.pool, w.team, "T", "").await.unwrap();
        let layout: TemplateLayout = serde_json::from_value(layout).unwrap();
        templates::set_layout(&w.pool, template, &layout)
            .await
            .unwrap();
        projects::update_template(&w.pool, w.project, Some(template))
            .await
            .unwrap();
        template
    }

    async fn book_section(w: &World) -> (String, Value) {
        let tree = w.tree().await;
        let book = tree
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["view"] == "book")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, section) = w.get(&format!("/sections/{book}")).await;
        assert_eq!(status, Status::Ok, "{section}");
        (book, section["data"].clone())
    }

    fn version_one() -> Value {
        json!({"root_views": ["book"], "views": [{"name": "book", "fields": [
            {"name": "title", "type": "text", "role": "title"},
            {"name": "pages", "type": "number"},
            {"name": "notes", "type": "text"},
            {"name": "meta", "type": "field_group", "fields": [
                {"name": "isbn", "type": "text"},
                {"name": "series", "type": "text"}
            ]}
        ]}]})
    }

    /// Changes of the template (removed, retyped and renamed fields, a group losing a field)
    /// never lose values: they are hidden, survive edits of the new version and come back with
    /// the old one.
    #[sqlx::test]
    async fn template_changes_keep_all_values(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        let old = use_layout(&w, version_one()).await;
        let (book, _) = book_section(&w).await;
        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&book: {
                    "title": {"type": "text", "value": "Book"},
                    "pages": {"type": "int", "value": 120},
                    "notes": {"type": "text", "value": "Old notes"},
                    "meta": {"type": "group", "value": {
                        "isbn": {"type": "text", "value": "978-3"},
                        "series": {"type": "text", "value": "Series"}
                    }}
                }}),
            )
            .await;
        assert_eq!(status, Status::Ok, "{body}");

        // version two: `pages` became text, `notes` a block editor, `series` left the group
        let new = use_layout(
            &w,
            json!({"root_views": ["book"], "views": [{"name": "book", "fields": [
                {"name": "title", "type": "text", "role": "title"},
                {"name": "pages", "type": "text"},
                {"name": "notes", "type": "block_editor"},
                {"name": "meta", "type": "field_group", "fields": [
                    {"name": "isbn", "type": "text"}
                ]}
            ]}]}),
        )
        .await;
        let (_, section) = book_section(&w).await;
        assert!(section["values"]["pages"].is_null());
        assert_eq!(section["values"]["notes"]["type"], "yrs");
        assert_eq!(section["orphaned_values"]["pages"]["value"], 120);
        assert_eq!(
            section["orphaned_values"]["notes_previous"]["value"],
            "Old notes"
        );
        // editing the group in the new version keeps its hidden field, writing the retyped
        // field moves its old value aside
        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&book: {
                    "meta": {"type": "group", "value": {
                        "isbn": {"type": "text", "value": "978-4"}
                    }},
                    "pages": {"type": "text", "value": "about 120"}
                }}),
            )
            .await;
        assert_eq!(status, Status::Ok, "{body}");

        // back to version one: everything is there again, with the edit
        projects::update_template(&w.pool, w.project, Some(old))
            .await
            .unwrap();
        let (_, section) = book_section(&w).await;
        let values = &section["values"];
        assert_eq!(values["title"]["value"], "Book");
        // the old int value is kept next to the text of version two
        assert_eq!(section["orphaned_values"]["pages"]["value"], "about 120");
        assert_eq!(section["orphaned_values"]["pages_previous"]["value"], 120);
        assert_eq!(values["meta"]["value"]["isbn"]["value"], "978-4");
        assert_eq!(values["meta"]["value"]["series"]["value"], "Series");
        // the old text value of `notes` was moved aside for the block editor's document
        assert_eq!(
            section["orphaned_values"]["notes_previous"]["value"],
            "Old notes"
        );
        assert_eq!(section["orphaned_values"]["notes"]["type"], "yrs");

        // and the document of version two is still there when switching again
        projects::update_template(&w.pool, w.project, Some(new))
            .await
            .unwrap();
        let (_, section) = book_section(&w).await;
        assert_eq!(section["values"]["notes"]["type"], "yrs");
        Ok(())
    }

    #[sqlx::test]
    async fn orphaned_values_can_be_resolved(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        use_layout(&w, version_one()).await;
        let (book, _) = book_section(&w).await;
        let (status, _) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&book: {
                    "pages": {"type": "int", "value": 120},
                    "notes": {"type": "text", "value": "Old notes"},
                    "title": {"type": "text", "value": "Book"}
                }}),
            )
            .await;
        assert_eq!(status, Status::Ok);
        use_layout(
            &w,
            json!({"root_views": ["book"], "views": [{"name": "book", "fields": [
                {"name": "headline", "type": "text", "role": "title"},
                {"name": "count", "type": "number"},
                {"name": "extra", "type": "list", "role": "custom_fields", "fields": [
                    {"name": "key", "type": "text"}, {"name": "value", "type": "text"}
                ]}
            ]}]}),
        )
        .await;
        let resolve = async |key: &str, action: Value| {
            let path = format!("/sections/{book}/orphaned_values/{key}");
            w.send(rocket::http::Method::Post, &path, action).await
        };

        // only into a field of the same type
        let (status, _) = resolve("pages", json!({"action": "move_to", "field": "headline"})).await;
        assert_eq!(status, Status::BadRequest);
        let (status, body) = resolve("pages", json!({"action": "move_to", "field": "count"})).await;
        assert_eq!(status, Status::Ok, "{body}");
        assert_eq!(body["data"]["values"]["count"]["value"], 120);

        let (status, body) = resolve("notes", json!({"action": "custom_field"})).await;
        assert_eq!(status, Status::Ok, "{body}");
        assert_eq!(
            body["data"]["values"]["extra"]["value"],
            json!([{"key": {"type": "text", "value": "notes"}, "value": {"type": "text", "value": "Old notes"}}])
        );

        let (status, body) = resolve("title", json!({"action": "delete"})).await;
        assert_eq!(status, Status::Ok, "{body}");
        assert_eq!(body["data"]["orphaned_values"], json!({}));
        let (status, _) = resolve("title", json!({"action": "delete"})).await;
        assert_eq!(status, Status::NotFound);
        Ok(())
    }

    /// Regressions of the review of #122: values the editor can't show or documents of fields
    /// groups are never lost by resolving orphaned values or editing lists
    #[sqlx::test]
    async fn resolving_and_list_edits_keep_hidden_values(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        use_layout(
            &w,
            json!({"root_views": ["book"], "views": [{"name": "book", "fields": [
                {"name": "old_meta", "type": "field_group", "fields": [{"name": "isbn", "type": "text"}]},
                {"name": "extra", "type": "text"},
                {"name": "rows", "type": "list", "fields": [
                    {"name": "a", "type": "text"}, {"name": "b", "type": "text"}
                ]}
            ]}]}),
        )
        .await;
        let (book, _) = book_section(&w).await;
        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&book: {
                    "old_meta": {"type": "group", "value": {"isbn": {"type": "text", "value": "978-3"}}},
                    "extra": {"type": "text", "value": "x"},
                    "rows": {"type": "list", "value": [{
                        "a": {"type": "text", "value": "A"}, "b": {"type": "text", "value": "B"}
                    }]}
                }}),
            )
            .await;
        assert_eq!(status, Status::Ok, "{body}");

        // `old_meta` is replaced by a group with a block editor, `extra` became the custom
        // fields, `b` left the list rows, and a field is named like an aside key
        use_layout(
            &w,
            json!({"root_views": ["book"], "views": [{"name": "book", "fields": [
                {"name": "meta", "type": "field_group", "fields": [
                    {"name": "isbn", "type": "text"}, {"name": "body", "type": "block_editor"}
                ]},
                {"name": "extra", "type": "list", "role": "custom_fields", "fields": [
                    {"name": "key", "type": "text"}, {"name": "value", "type": "text"}
                ]},
                {"name": "rows", "type": "list", "fields": [{"name": "a", "type": "text"}]},
                {"name": "rows_previous", "type": "list", "fields": [{"name": "a", "type": "text"}]}
            ]}]}),
        )
        .await;
        let (_, section) = book_section(&w).await;
        let doc = section["values"]["meta"]["value"]["body"].clone();
        assert_eq!(doc["type"], "yrs");
        let resolve = async |key: &str, action: Value| {
            let path = format!("/sections/{book}/orphaned_values/{key}");
            w.send(rocket::http::Method::Post, &path, action).await
        };

        // moving into the group keeps its document
        let (status, body) =
            resolve("old_meta", json!({"action": "move_to", "field": "meta"})).await;
        assert_eq!(status, Status::Ok, "{body}");
        assert_eq!(
            body["data"]["values"]["meta"]["value"]["isbn"]["value"],
            "978-3"
        );
        assert_eq!(body["data"]["values"]["meta"]["value"]["body"], doc);

        // the old value of the custom fields field becomes its only row
        let (status, body) = resolve("extra", json!({"action": "custom_field"})).await;
        assert_eq!(status, Status::Ok, "{body}");
        assert_eq!(
            body["data"]["values"]["extra"]["value"],
            json!([{"key": {"type": "text", "value": "extra"}, "value": {"type": "text", "value": "x"}}])
        );

        // editing the list moves the rows with the hidden `b` aside, not into `rows_previous`
        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&book: {"rows": {"type": "list", "value": [{"a": {"type": "text", "value": "A2"}}]}}}),
            )
            .await;
        assert_eq!(status, Status::Ok, "{body}");
        let (_, section) = book_section(&w).await;
        assert!(section["values"]["rows_previous"].is_null());
        assert_eq!(
            section["orphaned_values"]["rows_previous_2"]["value"][0]["b"]["value"],
            "B"
        );
        Ok(())
    }

    /// Only references the client adds are checked: a stored value it can't see (here a hidden
    /// group value) referencing a missing upload doesn't make its field unsaveable
    #[sqlx::test]
    async fn hidden_dangling_refs_dont_block_writes(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        use_layout(
            &w,
            json!({"root_views": ["book"], "views": [{"name": "book", "fields": [
                {"name": "media", "type": "field_group", "fields": [
                    {"name": "caption", "type": "text"},
                    {"name": "image", "type": "upload"}
                ]}
            ]}]}),
        )
        .await;
        let (book, _) = book_section(&w).await;
        let missing =
            |id: Uuid| json!({"type": "files", "value": [{"id": id, "filename": "a.png"}]});
        sqlx::query("UPDATE project_sections SET field_values = $2 WHERE id = $1")
            .bind(Uuid::parse_str(&book).unwrap())
            .bind(json!({"media": {"type": "group", "value": {"cover": missing(Uuid::new_v4())}}}))
            .execute(&w.pool)
            .await?;

        let caption = json!({"type": "text", "value": "Caption"});
        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&book: {"media": {"type": "group", "value": {"caption": caption}}}}),
            )
            .await;
        assert_eq!(status, Status::Ok, "{body}");
        let stored: Value =
            sqlx::query_scalar("SELECT field_values FROM project_sections WHERE id = $1")
                .bind(Uuid::parse_str(&book).unwrap())
                .fetch_one(&w.pool)
                .await?;
        assert_eq!(stored["media"]["value"]["caption"], caption);
        assert!(!stored["media"]["value"]["cover"].is_null());

        // a missing upload the client adds is still rejected
        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&book: {"media": {"type": "group", "value": {"image": missing(Uuid::new_v4())}}}}),
            )
            .await;
        assert_eq!(status, Status::UnprocessableEntity, "{body}");
        Ok(())
    }

    /// An uploaded file is deleted with the last saved reference to it, not while a value (also a
    /// hidden one, or one of another section) still references it
    #[sqlx::test]
    async fn removed_uploads_are_deleted(pool: PgPool) -> sqlx::Result<()> {
        use rocket::http::Method;
        let w = world(pool).await;
        let layout = |cover: &str| {
            json!({"root_views": ["book"], "views": [
                {"name": "book", "addable_views": ["chapter"], "fields": [{"name": "cover", "type": cover}]},
                {"name": "chapter", "fields": [{"name": "image", "type": "upload"}]}
            ]})
        };
        use_layout(&w, layout("upload")).await;
        let dir = w.settings.project_uploads_dir(w.project);
        std::fs::create_dir_all(&dir).unwrap();
        let upload = || {
            let id = Uuid::new_v4();
            std::fs::write(dir.join(id.to_string()), b"image").unwrap();
            id
        };
        let exists = |id: Uuid| dir.join(id.to_string()).exists();
        let files = |id: Uuid| json!({"type": "files", "value": [{"id": id, "filename": "a.png"}]});
        let patch = async |section: &str, field: &str, value: Value| {
            let (status, body) = w
                .send(Method::Patch, "/sections", json!({section: {field: value}}))
                .await;
            assert_eq!(status, Status::Ok, "{body}");
        };
        let delete_upload = async |id: Uuid| {
            let url = format!("/api/projects/{}/uploads/{id}", w.project);
            w.client.delete(url).dispatch().await.status()
        };
        let book = w.root("book").await;
        let (_, chapter) = w.add(&book, "chapter").await;
        let chapter = chapter["data"]["id"].as_str().unwrap().to_string();
        let book = book["id"].as_str().unwrap().to_string();

        // removing the only reference deletes the file
        let only = upload();
        patch(&book, "cover", files(only)).await;
        patch(&book, "cover", Value::Null).await;
        assert!(!exists(only));

        // a file another section references is kept, also by the upload route, until the section
        // is deleted
        let shared = upload();
        patch(&book, "cover", files(shared)).await;
        patch(&chapter, "image", files(shared)).await;
        patch(&book, "cover", Value::Null).await;
        assert!(exists(shared));
        assert_eq!(delete_upload(shared).await, Status::Ok);
        assert!(exists(shared));
        let path = format!("/sections/{chapter}");
        let (status, _) = w.send(Method::Delete, &path, Value::Null).await;
        assert_eq!(status, Status::Ok);
        assert!(!exists(shared));

        // a value moved aside, as its field changed its type, keeps its file
        let aside = upload();
        patch(&book, "cover", files(aside)).await;
        use_layout(&w, layout("text")).await;
        patch(&book, "cover", json!({"type": "text", "value": "none"})).await;
        assert!(exists(aside));

        // the upload route deletes a file whose reference was never saved
        let unsaved = upload();
        assert_eq!(delete_upload(unsaved).await, Status::Ok);
        assert!(!exists(unsaved));
        let _ = std::fs::remove_dir_all(&w.settings.data_path);
        Ok(())
    }

    /// Required sub sections of a child can't be deleted, the child can
    #[sqlx::test]
    async fn sub_sections_of_children_are_required(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        use_layout(
            &w,
            json!({"root_views": ["book"], "views": [
                {"name": "book", "addable_views": ["chapter"]},
                {"name": "chapter", "sub_views": ["abstract"]},
                {"name": "abstract", "fields": [{"name": "text", "type": "text"}]}
            ]}),
        )
        .await;
        let book = w.root("book").await;
        let (status, chapter) = w.add(&book, "chapter").await;
        assert_eq!(status, Status::Ok, "{chapter}");
        let chapter = &chapter["data"];
        for (id, expected) in [
            (chapter["sub"][0]["id"].as_str().unwrap(), Status::Conflict),
            (chapter["id"].as_str().unwrap(), Status::Ok),
        ] {
            let (status, _) = w
                .send(
                    rocket::http::Method::Delete,
                    &format!("/sections/{id}"),
                    Value::Null,
                )
                .await;
            assert_eq!(status, expected);
        }
        Ok(())
    }

    /// New sections get the defaults of their checkboxes, HTML fields are sanitized
    #[sqlx::test]
    async fn new_sections_and_html_fields(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        let contents = w.root(CONTENTS_VIEW).await;
        let (_, chapter) = w.add(&contents, SECTION_VIEW).await;
        let id = chapter["data"]["id"].as_str().unwrap().to_string();
        let (_, section) = w.get(&format!("/sections/{id}")).await;
        assert_eq!(
            section["data"]["values"][VISIBLE_IN_TOC],
            json!({"type": "bool", "value": true})
        );

        let metadata = w.root(METADATA_VIEW).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, body) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&metadata: {SHORT_ABSTRACT: {"type": "text",
                    "value": "<b>Hi</b><img src=x onerror=alert(1)><script>alert(2)</script>"}}}),
            )
            .await;
        assert_eq!(status, Status::Ok, "{body}");
        assert_eq!(
            body["data"][&metadata][SHORT_ABSTRACT]["value"],
            r#"<b>Hi</b><img src="x">"#
        );
        Ok(())
    }

    /// Sub sections of an orphaned section are orphaned too, so they can be deleted
    #[sqlx::test]
    async fn sub_sections_of_orphaned_sections_can_be_deleted(pool: PgPool) -> sqlx::Result<()> {
        let w = world(pool).await;
        use_layout(
            &w,
            json!({"root_views": ["book"], "views": [
                {"name": "book", "sub_views": ["front"]},
                {"name": "front", "fields": [{"name": "text", "type": "text"}]}
            ]}),
        )
        .await;
        let book = w.root("book").await;
        let front = book["sub"][0]["id"].as_str().unwrap().to_string();
        let (status, _) = w
            .send(
                rocket::http::Method::Delete,
                &format!("/sections/{front}"),
                Value::Null,
            )
            .await;
        assert_eq!(status, Status::Conflict, "required by the layout");

        use_layout(
            &w,
            json!({"root_views": ["article"], "views": [{"name": "article"}]}),
        )
        .await;
        let book = w.root("book").await;
        assert_eq!(book["sub"][0]["orphaned"], true);
        let (status, _) = w
            .send(
                rocket::http::Method::Delete,
                &format!("/sections/{front}"),
                Value::Null,
            )
            .await;
        assert_eq!(status, Status::Ok);
        Ok(())
    }

    /// Fields locked by another connection reject the whole patch, also when the request names a
    /// connection of another user; the holder and requests for unlocked fields write
    #[sqlx::test]
    async fn locked_fields_reject_patches(pool: PgPool) -> sqlx::Result<()> {
        use crate::projects::collab::{ClientMsg, FieldKey, Holder};
        use rocket::http::{Header, Method};
        let w = world(pool).await;
        let section = w.root(METADATA_VIEW).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let section_id: Uuid = section.parse().unwrap();
        let other = users::insert(&w.pool, "other@example.com", "Other", "hash", w.team)
            .await
            .unwrap()
            .id;
        let (mine, theirs) = (Uuid::new_v4(), Uuid::new_v4());
        // the tabs have the ids of their connections
        let (_, mut rx) =
            w.collab
                .join(w.project, Holder::new(mine, w.user, "Editor".into()), mine);
        let _rx_theirs = w
            .collab
            .join(w.project, Holder::new(theirs, other, "Other".into()), theirs);
        let lock = |conn: Uuid, field: &str| {
            let key = FieldKey {
                section_id,
                field: field.into(),
            };
            w.collab
                .handle(w.project, conn, ClientMsg::Lock(key), Instant::now());
        };
        lock(theirs, "title");
        lock(mine, "series");
        let text = |value: &str| json!({"type": "text", "value": value});
        let patch = async |tab: Option<Uuid>, body: Value| {
            let mut request = w
                .client
                .req(
                    Method::Patch,
                    format!("/api/projects/{}/sections", w.project),
                )
                .header(ContentType::JSON)
                .body(body.to_string());
            if let Some(tab) = tab {
                request = request.header(Header::new("X-Collab-Tab", tab.to_string()));
            }
            w.json(request.dispatch().await).await
        };

        // without a connection only unlocked fields are writable, nothing is written
        let (status, body) = patch(
            None,
            json!({&section: {"series": text("S"), SHORT_ABSTRACT: text("A")}}),
        )
        .await;
        assert_eq!(status, Status::Conflict, "{body}");
        let locked = &body["error"]["FieldsLocked"][&section];
        assert_eq!(locked["series"]["conn_id"], mine.to_string());
        assert_eq!(locked["series"]["name"], "Editor");
        assert!(locked[SHORT_ABSTRACT].is_null());
        assert_eq!(
            body["error_description"],
            "Some fields are being edited by someone else."
        );
        let (_, stored) = w.get(&format!("/sections/{section}")).await;
        assert!(stored["data"]["values"][SHORT_ABSTRACT].is_null());
        let (status, body) = patch(None, json!({&section: {SHORT_ABSTRACT: text("A")}})).await;
        assert_eq!(status, Status::Ok, "{body}");

        // the holder writes its field, but not the one of the other connection
        let (status, body) = patch(
            Some(mine),
            json!({&section: {"series": text("S"), "title": text("T")}}),
        )
        .await;
        assert_eq!(status, Status::Conflict, "{body}");
        assert_eq!(
            body["error"]["FieldsLocked"][&section]["title"]["conn_id"],
            theirs.to_string()
        );
        assert!(body["error"]["FieldsLocked"][&section]["series"].is_null());
        while rx.try_recv().is_ok() {}
        let (status, body) = patch(
            Some(mine),
            json!({&section: {"series": text("S"), SHORT_ABSTRACT: null}}),
        )
        .await;
        assert_eq!(status, Status::Ok, "{body}");
        // published to the others, not to the writer: only the patched fields, `null` for the
        // removed one
        let delivery = crate::projects::collab::next_values_changed(&mut rx).await;
        let msg: Value = serde_json::from_str(&delivery.text).unwrap();
        assert_eq!(msg["section_id"], section);
        assert!(!delivery.is_for(mine) && delivery.is_for(theirs));
        assert_eq!(
            msg["values"],
            json!({"series": text("S"), SHORT_ABSTRACT: null}),
            "{msg}"
        );
        assert_eq!(
            msg["orphaned_values"],
            json!({"series": null, SHORT_ABSTRACT: null}),
            "{msg}"
        );
        assert!(msg.get("origin").is_none());
        assert!(rx.try_recv().is_err(), "one values_changed is published");

        // a connection of another user isn't accepted as the request's one
        let (status, body) = patch(Some(theirs), json!({&section: {"title": text("T")}})).await;
        assert_eq!(status, Status::Conflict, "{body}");
        Ok(())
    }

    /// Resolving an orphaned value checks the locks of the fields it writes and publishes only
    /// them, without a `tree_changed`
    #[sqlx::test]
    async fn resolving_orphaned_values_respects_locks(pool: PgPool) -> sqlx::Result<()> {
        use crate::projects::collab::{ClientMsg, FieldKey, Holder};
        let w = world(pool).await;
        use_layout(&w, version_one()).await;
        let (book, _) = book_section(&w).await;
        let (status, _) = w
            .send(
                rocket::http::Method::Patch,
                "/sections",
                json!({&book: {"pages": {"type": "int", "value": 120}}}),
            )
            .await;
        assert_eq!(status, Status::Ok);
        use_layout(
            &w,
            json!({"root_views": ["book"], "views": [{"name": "book", "fields": [
                {"name": "title", "type": "text", "role": "title"},
                {"name": "count", "type": "number"}
            ]}]}),
        )
        .await;
        let (status, _) = w.get(&format!("/sections/{book}")).await;
        assert_eq!(status, Status::Ok);
        let (holder, observer) = (Uuid::new_v4(), Uuid::new_v4());
        let _rx_holder = w.collab.join(
            w.project,
            Holder::new(holder, Uuid::new_v4(), "Other".into()),
            Uuid::new_v4(),
        );
        let (_, mut rx) = w.collab.join(
            w.project,
            Holder::new(observer, Uuid::new_v4(), "Observer".into()),
            Uuid::new_v4(),
        );
        let count = FieldKey {
            section_id: book.parse().unwrap(),
            field: "count".into(),
        };
        w.collab.handle(
            w.project,
            holder,
            ClientMsg::Lock(count.clone()),
            Instant::now(),
        );
        let path = format!("/sections/{book}/orphaned_values/pages");
        let move_to = json!({"action": "move_to", "field": "count"});

        let (status, body) = w
            .send(rocket::http::Method::Post, &path, move_to.clone())
            .await;
        assert_eq!(status, Status::Conflict, "{body}");
        assert_eq!(
            body["error"]["FieldsLocked"][&book]["count"]["conn_id"],
            holder.to_string()
        );
        let (_, section) = w.get(&format!("/sections/{book}")).await;
        assert_eq!(section["data"]["orphaned_values"]["pages"]["value"], 120);

        w.collab
            .handle(w.project, holder, ClientMsg::Unlock(count), Instant::now());
        while rx.try_recv().is_ok() {}
        let (status, body) = w.send(rocket::http::Method::Post, &path, move_to).await;
        assert_eq!(status, Status::Ok, "{body}");
        let delivery = crate::projects::collab::next_values_changed(&mut rx).await;
        assert!(delivery.is_for(observer));
        assert_eq!(
            serde_json::from_str::<Value>(&delivery.text).unwrap(),
            json!({
                "type": "values_changed",
                "section_id": book,
                "values": {"count": {"type": "int", "value": 120}, "pages": null},
                "orphaned_values": {"count": null, "pages": null},
                "persons": {}
            })
        );
        assert!(rx.try_recv().is_err());
        Ok(())
    }
}
