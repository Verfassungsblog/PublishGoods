//! `project_sections` / `project_section_docs` / `project_section_persons`: the content of v2
//! projects, one row per [`Section`].
//!
//! Root sections are identified by `slot` = root view name, sub sections by `slot` = sub view
//! name below their parent, children have no slot and are ordered by `position` (float gaps,
//! renormalized when they run out, like the old `sections`). Every query is scoped by
//! `project_id`, so ids of other projects resolve to `NotFound`.
//!
//! [`write_values`] is the only way to change `field_values`. It merges in SQL (concurrent
//! patches of different fields don't lose updates) and keeps the side tables and the cached
//! `projects.title` in sync.

use super::DbError;
use crate::templates_editor::legacy_template::legacy_layout;
use crate::templates_editor::template::{
    FieldRole, FieldValue, FieldValues, ProjectViews, Section, TemplateLayout,
};
use crate::templates_editor::values::{self, Reconciled};
use serde::Serialize;
use sqlx::postgres::PgExecutor;
use sqlx::types::Json;
use sqlx::{FromRow, PgConnection, PgPool};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Gap between the positions of newly appended children
const POSITION_GAP: f64 = 1000.0;

/// A section row without its descendants
#[derive(Debug, Clone, PartialEq, Serialize, FromRow)]
pub struct StoredSection {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    /// Root view name for root sections, sub view name for sub sections, `None` for children
    pub slot: Option<String>,
    pub view: String,
    #[sqlx(rename = "field_values", json)]
    pub values: FieldValues,
}

/// The layout of a project's template (see `templates::get_layout`), or the [`legacy_layout`]
/// if it has no template.
pub async fn layout_for<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
) -> Result<TemplateLayout, DbError> {
    let layout: Option<(Option<Json<TemplateLayout>>,)> = sqlx::query_as(
        "SELECT t.layout FROM projects p LEFT JOIN project_templates t ON t.id = p.template_id
         WHERE p.id = $1",
    )
    .bind(project_id)
    .fetch_optional(exec)
    .await?;
    let (layout,) = layout.ok_or(DbError::NotFound("project"))?;
    Ok(layout.map_or_else(legacy_layout, |Json(layout)| layout))
}

/// Whether the project has any sections (i.e. has been created or migrated as v2 project).
/// Only used by tests.
#[cfg(test)]
pub async fn has_sections<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
) -> Result<bool, DbError> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM project_sections WHERE project_id = $1)")
            .bind(project_id)
            .fetch_one(exec)
            .await?,
    )
}

/// One section row, scoped to the project
pub async fn get<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
    id: Uuid,
) -> Result<StoredSection, DbError> {
    sqlx::query_as(
        "SELECT id, parent_id, slot, view, field_values FROM project_sections
         WHERE project_id = $1 AND id = $2",
    )
    .bind(project_id)
    .bind(id)
    .fetch_optional(exec)
    .await?
    .ok_or(DbError::NotFound("section"))
}

/// The names of the top level fields of the section's view in the layout of the project (see
/// [`layout_for`]), none if the view isn't in it; `NotFound` if the project has no such section
pub async fn top_level_fields(
    pool: &PgPool,
    project_id: Uuid,
    id: Uuid,
) -> Result<Vec<String>, DbError> {
    let view = async {
        sqlx::query_scalar::<_, String>(
            "SELECT view FROM project_sections WHERE project_id = $1 AND id = $2",
        )
        .bind(project_id)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(DbError::NotFound("section"))
    };
    let (layout, view) = tokio::try_join!(layout_for(pool, project_id), view)?;
    Ok(layout
        .view(&view)
        .map(|view| view.fields.iter().map(|field| field.name.clone()).collect())
        .unwrap_or_default())
}

/// The section rows with the given ids, scoped to the project (ids of other projects are left
/// out)
pub async fn get_many<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
    ids: &[Uuid],
) -> Result<Vec<StoredSection>, DbError> {
    Ok(sqlx::query_as(
        "SELECT id, parent_id, slot, view, field_values FROM project_sections
         WHERE project_id = $1 AND id = ANY($2)",
    )
    .bind(project_id)
    .bind(ids)
    .fetch_all(exec)
    .await?)
}

/// The whole content of the project. Rows whose parent is missing can't exist (foreign key),
/// rows on a cycle are left out.
pub async fn get_tree<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
) -> Result<ProjectViews, DbError> {
    let rows: Vec<StoredSection> = sqlx::query_as(
        "SELECT id, parent_id, slot, view, field_values FROM project_sections
         WHERE project_id = $1 ORDER BY position, created_at, id",
    )
    .bind(project_id)
    .fetch_all(exec)
    .await?;

    // rows are ordered by position, so children keep their order
    let mut by_parent: HashMap<Option<Uuid>, Vec<StoredSection>> = HashMap::new();
    for row in rows {
        by_parent.entry(row.parent_id).or_default().push(row);
    }
    fn build(
        row: StoredSection,
        by_parent: &mut HashMap<Option<Uuid>, Vec<StoredSection>>,
    ) -> Section {
        let mut section = Section {
            id: row.id,
            view: row.view,
            values: row.values,
            sub_sections: HashMap::new(),
            children: vec![],
        };
        for below in by_parent.remove(&Some(row.id)).unwrap_or_default() {
            match below.slot.clone() {
                Some(slot) => {
                    section.sub_sections.insert(slot, build(below, by_parent));
                }
                None => section.children.push(build(below, by_parent)),
            }
        }
        section
    }
    let roots = by_parent.remove(&None).unwrap_or_default();
    Ok(ProjectViews(
        roots
            .into_iter()
            .filter_map(|row| Some((row.slot.clone()?, build(row, &mut by_parent))))
            .collect(),
    ))
}

/// Inserts `section` with its whole subtree (and the references of its values) at once. `slot`
/// must be set for root and sub sections, `position` is only used for children.
pub async fn insert_tree(
    conn: &mut PgConnection,
    project_id: Uuid,
    parent_id: Option<Uuid>,
    slot: Option<&str>,
    position: f64,
    section: &Section,
) -> Result<(), DbError> {
    #[derive(Default)]
    struct Rows<'a> {
        ids: Vec<Uuid>,
        parents: Vec<Option<Uuid>>,
        slots: Vec<Option<String>>,
        views: Vec<&'a str>,
        positions: Vec<f64>,
        values: Vec<Json<&'a FieldValues>>,
    }
    let mut rows = Rows::default();
    let mut refs: Vec<(Uuid, values::Refs)> = vec![];
    let mut stack = vec![(parent_id, slot.map(str::to_string), position, section)];
    while let Some((parent_id, slot, position, section)) = stack.pop() {
        rows.ids.push(section.id);
        rows.parents.push(parent_id);
        rows.slots.push(slot);
        rows.views.push(&section.view);
        rows.positions.push(position);
        rows.values.push(Json(&section.values));
        refs.push((section.id, values::collect_refs(&section.values)));
        for (slot, sub_section) in &section.sub_sections {
            stack.push((Some(section.id), Some(slot.clone()), 0.0, sub_section));
        }
        for (index, child) in section.children.iter().enumerate() {
            stack.push((
                Some(section.id),
                None,
                (index + 1) as f64 * POSITION_GAP,
                child,
            ));
        }
    }
    // the foreign key to the parent is checked at the end of the statement
    sqlx::query(
        "INSERT INTO project_sections (id, project_id, parent_id, slot, view, position, field_values)
         SELECT id, $1, parent, slot, view, pos, vals
         FROM UNNEST($2::uuid[], $3::uuid[], $4::text[], $5::text[], $6::float8[], $7::jsonb[])
             AS t(id, parent, slot, view, pos, vals)",
    )
    .bind(project_id)
    .bind(&rows.ids)
    .bind(&rows.parents)
    .bind(&rows.slots)
    .bind(&rows.views)
    .bind(&rows.positions)
    .bind(&rows.values)
    .execute(&mut *conn)
    .await?;
    insert_refs(conn, project_id, refs).await
}

/// Creates the sections of a new project: one per root view of `layout` (with their sub views),
/// the `title` stored in the field with the `Title` role of the first root view that has one.
pub async fn create_for_project(
    conn: &mut PgConnection,
    project_id: Uuid,
    layout: &TemplateLayout,
    title: &str,
) -> Result<ProjectViews, DbError> {
    let mut tree = ProjectViews::default();
    values::reconcile(layout, &mut tree);
    if let Some((root, field)) = values::root_role_field(layout, FieldRole::Title)
        && let Some(section) = tree.0.get_mut(root)
    {
        field.set(section, FieldValue::Text(title.to_string()));
    }
    for (slot, section) in &tree.0 {
        insert_tree(conn, project_id, None, Some(slot), 0.0, section).await?;
    }
    Ok(tree)
}

/// Adds the side table rows of the references of fresh sections
async fn insert_refs(
    conn: &mut PgConnection,
    project_id: Uuid,
    refs: Vec<(Uuid, values::Refs)>,
) -> Result<(), DbError> {
    // (section ids, referenced ids, field paths)
    type Columns = (Vec<Uuid>, Vec<Uuid>, Vec<String>);
    let (mut persons, mut docs): (Columns, Columns) = Default::default();
    for (section_id, refs) in refs {
        for (columns, refs) in [(&mut persons, refs.persons), (&mut docs, refs.docs)] {
            for (id, path) in refs {
                columns.0.push(section_id);
                columns.1.push(id);
                columns.2.push(path);
            }
        }
    }
    if !persons.0.is_empty() {
        let (sections, ids, paths) = persons;
        sqlx::query(
            "INSERT INTO project_section_persons (section_id, person_id, field_path)
             SELECT * FROM UNNEST($1::uuid[], $2::uuid[], $3::text[])",
        )
        .bind(&sections)
        .bind(&ids)
        .bind(&paths)
        .execute(&mut *conn)
        .await?;
    }
    if !docs.0.is_empty() {
        let (sections, ids, paths) = docs;
        sqlx::query(
            "INSERT INTO project_section_docs (doc_id, section_id, project_id, field_path)
             SELECT d, s, $1, p FROM UNNEST($2::uuid[], $3::uuid[], $4::text[]) AS t(s, d, p)",
        )
        .bind(project_id)
        .bind(&sections)
        .bind(&ids)
        .bind(&paths)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Rewrites the side tables of a section whose values changed from `old` to `new`, only the
/// tables whose references changed
async fn sync_refs(
    conn: &mut PgConnection,
    project_id: Uuid,
    section_id: Uuid,
    old: &FieldValues,
    new: &FieldValues,
) -> Result<(), DbError> {
    let (mut old, mut new) = (values::collect_refs(old), values::collect_refs(new));
    old.persons.sort();
    new.persons.sort();
    old.docs.sort();
    new.docs.sort();
    let mut fresh = values::Refs::default();
    if old.persons != new.persons {
        sqlx::query("DELETE FROM project_section_persons WHERE section_id = $1")
            .bind(section_id)
            .execute(&mut *conn)
            .await?;
        fresh.persons = new.persons;
    }
    if old.docs != new.docs {
        sqlx::query("DELETE FROM project_section_docs WHERE section_id = $1")
            .bind(section_id)
            .execute(&mut *conn)
            .await?;
        fresh.docs = new.docs;
    }
    insert_refs(conn, project_id, vec![(section_id, fresh)]).await
}

/// Sets the top level fields in `set` and removes the ones in `remove`, merging into the stored
/// values in SQL. Values are not validated here (see `values::validate_value`). Returns the new
/// values.
///
/// If the change touches the field with the `Title` role of the first root view that has one,
/// `projects.title` is updated as well, unless the title was emptied (it is a cache for the
/// dashboard, person usage and export file names).
pub async fn write_values(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
    set: &FieldValues,
    remove: &[String],
    layout: &TemplateLayout,
) -> Result<FieldValues, DbError> {
    let row: Option<(Json<FieldValues>, Json<FieldValues>, String)> = sqlx::query_as(
        "UPDATE project_sections s
         SET field_values = (s.field_values || $3) - $4::text[], updated_at = now()
         FROM (SELECT id, field_values FROM project_sections
               WHERE project_id = $1 AND id = $2 FOR UPDATE) old
         WHERE s.id = old.id
         RETURNING s.field_values, old.field_values, s.view",
    )
    .bind(project_id)
    .bind(id)
    .bind(Json(set))
    .bind(remove)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((Json(values), Json(old), view)) = row else {
        return Err(DbError::NotFound("section"));
    };
    sync_refs(conn, project_id, id, &old, &values).await?;

    if let Some((title_view, title)) = title_field(layout) {
        let top = &title.field_path[0];
        if view == title_view
            && (set.0.contains_key(top) || remove.contains(top))
            && title_section(conn, project_id, layout).await? == Some(id)
        {
            store_title(conn, project_id, &title, &values).await?;
        }
    }
    Ok(values)
}

/// Sets `projects.title` from the field with the `Title` role (see [`title_field`]), e.g. after
/// the template changed. Keeps the title if the layout has no such field or it is empty. A title
/// field that was never filled (e.g. of the template switched to) gets the project's title.
///
/// Takes [`lock_project`], so `conn` should be a transaction: the title field may be in a group,
/// which is written as a whole from the values read here, and a concurrent patch of another field
/// of the group would be lost otherwise.
pub async fn sync_title(
    conn: &mut PgConnection,
    project_id: Uuid,
    layout: &TemplateLayout,
) -> Result<(), DbError> {
    let Some((_, title)) = title_field(layout) else {
        return Ok(());
    };
    match lock_project(conn, project_id).await {
        // deleted in the meantime, nothing to sync
        Err(DbError::NotFound(_)) => return Ok(()),
        result => result?,
    };
    let Some(id) = title_section(conn, project_id, layout).await? else {
        return Ok(());
    };
    let mut values = get(&mut *conn, project_id, id).await?.values;
    if title.stored_in(&values).is_none() {
        let name = super::projects::get_title(&mut *conn, project_id).await?;
        if let Some((top, value)) = title.set_in(&mut values, FieldValue::Text(name)) {
            write_values(
                conn,
                project_id,
                id,
                &FieldValues(HashMap::from([(top, value)])),
                &[],
                layout,
            )
            .await?;
        }
        return Ok(());
    }
    store_title(conn, project_id, &title, &values).await
}

/// After the layout of a template was saved as `new` (formerly `old`): if the title is in another
/// field now, updates the cached `projects.title` of the template's projects (see
/// [`sync_title`]). Returns the (v2) projects of the template if the layout changed, e.g. to tell
/// their editors (see `projects::collab`); a project whose title couldn't be synced is logged and
/// returned as well, its stale title is fixed by the next write of the title field.
pub async fn template_layout_changed(
    pool: &PgPool,
    template_id: Uuid,
    old: &TemplateLayout,
    new: &TemplateLayout,
) -> Result<Vec<Uuid>, DbError> {
    // layouts aren't `PartialEq`, their JSON is
    if serde_json::to_value(old).ok() == serde_json::to_value(new).ok() {
        return Ok(vec![]);
    }
    let projects: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM projects WHERE template_id = $1 AND v2_migrated")
            .bind(template_id)
            .fetch_all(pool)
            .await?;
    let location =
        |layout| title_field(layout).map(|(view, field)| (view, field.sub_path, field.field_path));
    if location(old) != location(new) {
        for &project_id in &projects {
            let synced = async {
                let mut tx = pool.begin().await?;
                sync_title(&mut tx, project_id, new).await?;
                tx.commit().await.map_err(DbError::from)
            };
            if let Err(e) = synced.await {
                error!("Couldn't update the title of project {project_id} of template {template_id}: {e:?}");
            }
        }
    }
    Ok(projects)
}

/// Sets `projects.title` from the `title` field in `values`, those of the section holding it
async fn store_title(
    conn: &mut PgConnection,
    project_id: Uuid,
    title: &values::RoleField<'_>,
    values: &FieldValues,
) -> Result<(), DbError> {
    // an emptied or removed title doesn't blank the name the project is known by
    let text = match title.get_in(values) {
        Some(FieldValue::Text(text)) if !text.is_empty() => text.clone(),
        _ => return Ok(()),
    };
    sqlx::query("UPDATE projects SET title = $2 WHERE id = $1")
        .bind(project_id)
        .bind(text)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The view holding the title of the project (the `Title` role of the first root view that has
/// one, possibly in a sub view) and where to find it
fn title_field(layout: &TemplateLayout) -> Option<(String, values::RoleField<'_>)> {
    let (root, field) = values::root_role_field(layout, FieldRole::Title)?;
    let view = field
        .sub_path
        .last()
        .map_or(root, String::as_str)
        .to_string();
    Some((view, field))
}

/// Id of the section holding the project title, see [`title_field`]
async fn title_section(
    conn: &mut PgConnection,
    project_id: Uuid,
    layout: &TemplateLayout,
) -> Result<Option<Uuid>, DbError> {
    let Some((root, field)) = values::root_role_field(layout, FieldRole::Title) else {
        return Ok(None);
    };
    let mut id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM project_sections WHERE project_id = $1 AND parent_id IS NULL AND slot = $2",
    )
    .bind(project_id)
    .bind(root)
    .fetch_optional(&mut *conn)
    .await?;
    for slot in &field.sub_path {
        let Some(parent) = id else { break };
        id = sqlx::query_scalar(
            "SELECT id FROM project_sections WHERE project_id = $1 AND parent_id = $2 AND slot = $3",
        )
        .bind(project_id)
        .bind(parent)
        .bind(slot)
        .fetch_optional(&mut *conn)
        .await?;
    }
    Ok(id)
}

/// Serializes changes of the children of `parent_id`, so positions computed from MAX(position)
/// don't race. Released at the end of the transaction.
async fn lock_children(conn: &mut PgConnection, parent_id: Uuid) -> Result<(), DbError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1)::bigint)")
        .bind(format!("project_sections:children:{parent_id}"))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Position for a child of `parent_id` placed directly after its child `after`, renormalizing
/// the siblings if the gap ran out. `moving` is left out of the siblings (when moving a child
/// within its parent).
async fn position_after(
    conn: &mut PgConnection,
    project_id: Uuid,
    parent_id: Uuid,
    after: Uuid,
    moving: Option<Uuid>,
) -> Result<f64, DbError> {
    let (after_position, next) = neighbours(conn, project_id, parent_id, after, moving).await?;
    match next {
        None => Ok(after_position + POSITION_GAP),
        Some(next) if next - after_position >= 1e-6 => Ok((after_position + next) / 2.0),
        Some(_) => {
            renormalize_children(conn, parent_id).await?;
            let (after_position, next) =
                neighbours(conn, project_id, parent_id, after, moving).await?;
            Ok(next.map_or(after_position + POSITION_GAP, |next| {
                (after_position + next) / 2.0
            }))
        }
    }
}

/// The position of the child `after` of `parent_id`, and of the child following it (leaving out
/// `moving`)
async fn neighbours(
    conn: &mut PgConnection,
    project_id: Uuid,
    parent_id: Uuid,
    after: Uuid,
    moving: Option<Uuid>,
) -> Result<(f64, Option<f64>), DbError> {
    sqlx::query_as(
        "SELECT a.position,
                (SELECT n.position FROM project_sections n
                 WHERE n.parent_id = $2 AND n.slot IS NULL AND n.position > a.position
                   AND n.id IS DISTINCT FROM $4
                 ORDER BY n.position LIMIT 1)
         FROM project_sections a
         WHERE a.project_id = $1 AND a.parent_id = $2 AND a.id = $3 AND a.slot IS NULL",
    )
    .bind(project_id)
    .bind(parent_id)
    .bind(after)
    .bind(moving)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(DbError::NotFound("section"))
}

/// Re-spaces the children of `parent_id` to `1000, 2000, …`
async fn renormalize_children(conn: &mut PgConnection, parent_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE project_sections s SET position = t.rn * $2
         FROM (SELECT id, row_number() OVER (ORDER BY position, created_at, id) AS rn
               FROM project_sections WHERE parent_id = $1 AND slot IS NULL) t
         WHERE s.id = t.id",
    )
    .bind(parent_id)
    .bind(POSITION_GAP)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Position after the last child of `parent_id`
async fn position_at_end(conn: &mut PgConnection, parent_id: Uuid) -> Result<f64, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(MAX(position), 0) + $2 FROM project_sections
         WHERE parent_id = $1 AND slot IS NULL",
    )
    .bind(parent_id)
    .bind(POSITION_GAP)
    .fetch_one(&mut *conn)
    .await?)
}

/// Adds `section` (with its subtree) as child of `parent_id`, directly after the child `after`
/// or at the end.
pub async fn add_child(
    conn: &mut PgConnection,
    project_id: Uuid,
    parent_id: Uuid,
    after: Option<Uuid>,
    section: &Section,
) -> Result<(), DbError> {
    // the parent must belong to the project
    get(&mut *conn, project_id, parent_id).await?;
    lock_children(conn, parent_id).await?;
    let position = match after {
        Some(after) => position_after(conn, project_id, parent_id, after, None).await?,
        None => position_at_end(conn, parent_id).await?,
    };
    insert_tree(conn, project_id, Some(parent_id), None, position, section).await
}

/// What [`delete_subtree`] deleted, whose files the caller has to delete
#[derive(Debug, Default, PartialEq)]
pub struct DeletedSubtree {
    /// The deleted sections: the section and the ones below it
    pub sections: Vec<Uuid>,
    /// The yrs documents of the deleted sections
    pub docs: Vec<Uuid>,
    /// The uploaded files referenced by the deleted sections, possibly still referenced by other
    /// sections (see [`unreferenced_files`])
    pub files: Vec<Uuid>,
}

/// Deletes a section with its subtree
pub async fn delete_subtree(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
) -> Result<DeletedSubtree, DbError> {
    let rows: Vec<(Uuid, Json<FieldValues>, Vec<Uuid>)> = sqlx::query_as(
        "WITH RECURSIVE subtree AS (
             SELECT id FROM project_sections WHERE id = $1 AND project_id = $2
             UNION ALL
             SELECT s.id FROM project_sections s JOIN subtree t ON s.parent_id = t.id
         )
         SELECT s.id, s.field_values,
                ARRAY(SELECT d.doc_id FROM project_section_docs d WHERE d.section_id = s.id)
         FROM project_sections s JOIN subtree t ON s.id = t.id",
    )
    .bind(id)
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut deleted = DeletedSubtree::default();
    for (section, Json(values), docs) in rows {
        deleted.sections.push(section);
        deleted.docs.extend(docs);
        deleted.files.extend(
            values::collect_refs(&values)
                .files
                .into_iter()
                .map(|(file, _)| file),
        );
    }
    let result = sqlx::query("DELETE FROM project_sections WHERE id = $1 AND project_id = $2")
        .bind(id)
        .bind(project_id)
        .execute(&mut *conn)
        .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound("section"));
    }
    Ok(deleted)
}

/// The uploaded files of `files` that no value of a section of the project references (also no
/// value that doesn't fit the layout), e.g. to delete them after their last reference was
/// removed. Only ids that were referenced by a value may be passed: images of block editors are
/// uploaded to the same directory, but are referenced by their documents. An id mentioned
/// anywhere in the values counts as referenced, so a referenced file is never returned.
pub async fn unreferenced_files<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
    files: &[Uuid],
) -> Result<Vec<Uuid>, DbError> {
    if files.is_empty() {
        return Ok(vec![]);
    }
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT f FROM UNNEST($2::uuid[]) AS f
         WHERE NOT EXISTS (SELECT 1 FROM project_sections
                           WHERE project_id = $1 AND strpos(field_values::text, f::text) > 0)",
    )
    .bind(project_id)
    .bind(files)
    .fetch_all(exec)
    .await?)
}

/// Whether `id` is `ancestor` or below it
async fn is_in_subtree(conn: &mut PgConnection, ancestor: Uuid, id: Uuid) -> Result<bool, DbError> {
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE ancestors AS (
             SELECT id, parent_id FROM project_sections WHERE id = $2
             UNION ALL
             SELECT s.id, s.parent_id FROM project_sections s JOIN ancestors a ON s.id = a.parent_id
         )
         SELECT EXISTS(SELECT 1 FROM ancestors WHERE id = $1)",
    )
    .bind(ancestor)
    .bind(id)
    .fetch_one(&mut *conn)
    .await?)
}

/// Moves the child `id` to `new_parent` at `position`, rejecting moves into its own subtree.
/// The caller holds [`lock_project`], so two moves can't each pass the cycle check and make two
/// sections each other's parent.
async fn move_to(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
    new_parent: Uuid,
    position: f64,
) -> Result<(), DbError> {
    if is_in_subtree(conn, id, new_parent).await? {
        return Err(DbError::Conflict(
            "a section can't be moved into itself".to_string(),
        ));
    }
    let result = sqlx::query(
        "UPDATE project_sections SET parent_id = $3, position = $4, updated_at = now()
         WHERE project_id = $1 AND id = $2 AND slot IS NULL",
    )
    .bind(project_id)
    .bind(id)
    .bind(new_parent)
    .bind(position)
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound("section"));
    }
    Ok(())
}

/// Moves the child `id` directly after the child `after` of `parent_id`. The caller holds
/// [`lock_project`] and checks that `after` is a child of `parent_id`, which accepts the view.
pub async fn move_after(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
    parent_id: Uuid,
    after: Uuid,
) -> Result<(), DbError> {
    if id == after {
        return Ok(());
    }
    lock_children(conn, parent_id).await?;
    let position = position_after(conn, project_id, parent_id, after, Some(id)).await?;
    move_to(conn, project_id, id, parent_id, position).await
}

/// Moves the child `id` to become the first child of `parent_id`. The caller holds
/// [`lock_project`] and checks that the parent exists and accepts the view.
pub async fn move_child_of(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
    parent_id: Uuid,
) -> Result<(), DbError> {
    lock_children(conn, parent_id).await?;
    let min: Option<f64> = sqlx::query_scalar(
        "SELECT MIN(position) FROM project_sections WHERE parent_id = $1 AND slot IS NULL AND id != $2",
    )
    .bind(parent_id)
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let position = min.map_or(POSITION_GAP, |min| min - POSITION_GAP);
    move_to(conn, project_id, id, parent_id, position).await
}

/// The project a yrs document belongs to
pub async fn project_of_doc<'e>(
    exec: impl PgExecutor<'e>,
    doc_id: Uuid,
) -> Result<Option<Uuid>, DbError> {
    Ok(
        sqlx::query_scalar("SELECT project_id FROM project_section_docs WHERE doc_id = $1")
            .bind(doc_id)
            .fetch_optional(exec)
            .await?,
    )
}

/// Like [`project_of_doc`], and locks the document's row until the end of the transaction: deleting
/// the document (with its section or project) waits, so its file isn't written after the delete
/// removed it.
pub async fn lock_doc(conn: &mut PgConnection, doc_id: Uuid) -> Result<Option<Uuid>, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT project_id FROM project_section_docs WHERE doc_id = $1 FOR SHARE",
    )
    .bind(doc_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// All yrs documents of the project, e.g. to delete their files with the project. Includes the
/// documents of the old `sections` (keyed by section id), which a project whose conversion to v2
/// failed has no `project_section_docs` rows for.
pub async fn all_doc_ids<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
) -> Result<Vec<Uuid>, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT doc_id FROM project_section_docs WHERE project_id = $1
         UNION SELECT id FROM sections WHERE project_id = $1",
    )
    .bind(project_id)
    .fetch_all(exec)
    .await?)
}

/// What [`reconcile`] added and the value `under_lock` returned while the project was locked
/// for it, `None` if nothing was missing
pub type ReconciledUnderLock<T> = Option<(T, Vec<Reconciled>)>;

/// The layout of the project, its complete tree and what was added, see [`reconcile`]
pub async fn reconcile_project<T>(
    pool: &PgPool,
    project_id: Uuid,
    under_lock: impl FnOnce() -> T,
) -> Result<(TemplateLayout, ProjectViews, ReconciledUnderLock<T>), DbError> {
    let layout = layout_for(pool, project_id).await?;
    reconcile(pool, project_id, layout, under_lock).await
}

/// Adds what the layout requires but the project lacks (see [`values::reconcile`]) and returns
/// the layout, the complete tree and the changes, e.g. to tell the editors (see
/// `CollabManager::reconcile`, whose `under_lock` takes the ticket ordering the notifications
/// with the commits). Only locks and writes if something is missing; the layout is read again
/// under the lock then, in case the template changed in the meantime.
pub async fn reconcile<T>(
    pool: &PgPool,
    project_id: Uuid,
    layout: TemplateLayout,
    under_lock: impl FnOnce() -> T,
) -> Result<(TemplateLayout, ProjectViews, ReconciledUnderLock<T>), DbError> {
    let mut tree = get_tree(pool, project_id).await?;
    if !values::needs_reconcile(&layout, &tree) {
        return Ok((layout, tree, None));
    }

    let mut tx = pool.begin().await?;
    if !lock_project(&mut tx, project_id).await? {
        // its old data would be hidden for good behind the new sections
        return Err(DbError::Conflict(
            "the project hasn't been converted to v2 yet".to_string(),
        ));
    }
    let locked = under_lock();
    let layout = layout_for(&mut *tx, project_id).await?;
    tree = get_tree(&mut *tx, project_id).await?;
    let changes = values::reconcile(&layout, &mut tree);
    apply_reconciled(&mut tx, project_id, &changes, &layout).await?;
    tx.commit().await?;
    Ok((layout, tree, Some((locked, changes))))
}

/// Like [`reconcile_project`] after the template of the project changed: also updates the cached
/// `projects.title`, as the title may be in another field now
pub async fn template_changed(
    pool: &PgPool,
    project_id: Uuid,
) -> Result<(TemplateLayout, ProjectViews), DbError> {
    let (layout, tree, _) = reconcile_project(pool, project_id, || ()).await?;
    let mut tx = pool.begin().await?;
    sync_title(&mut tx, project_id, &layout).await?;
    tx.commit().await?;
    Ok((layout, tree))
}

/// Locks the project row until the end of the transaction, `NotFound` if it doesn't exist.
/// Returns whether the project has been converted to v2 (see `db::template_v2_migration`).
/// `NO KEY UPDATE` serializes the lockers (and deleting the project) without blocking inserts
/// that reference the project, whose FK checks only take a key share lock.
pub async fn lock_project(conn: &mut PgConnection, project_id: Uuid) -> Result<bool, DbError> {
    sqlx::query_scalar!(
        "SELECT v2_migrated FROM projects WHERE id = $1 FOR NO KEY UPDATE",
        project_id
    )
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(DbError::NotFound("project"))
}

/// Writes the changes of [`values::reconcile`]
pub async fn apply_reconciled(
    conn: &mut PgConnection,
    project_id: Uuid,
    changes: &[Reconciled],
    layout: &TemplateLayout,
) -> Result<(), DbError> {
    for change in changes {
        match change {
            Reconciled::Section {
                parent_id,
                slot,
                section,
            } => insert_tree(conn, project_id, *parent_id, Some(slot), 0.0, section).await?,
            Reconciled::Fields {
                section_id, set, ..
            } => {
                write_values(conn, project_id, *section_id, set, &[], layout).await?;
            }
        }
    }
    Ok(())
}

/// Every person referenced in `values` (recursively), for callers that resolve them
pub fn person_ids(values: &FieldValues) -> Vec<Uuid> {
    values::collect_refs(values)
        .persons
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// Replaces references to persons not in `linkable` with a name, from `names` if the person
/// exists. Data migrated from before the foreign keys and scope checks can reference persons that
/// are missing or belong to another team. Returns the replaced ids.
pub fn replace_unlinkable_persons(
    section: &mut Section,
    linkable: &HashSet<Uuid>,
    names: &HashMap<Uuid, String>,
) -> Vec<Uuid> {
    let mut replaced = Vec::new();
    for id in person_ids(&section.values) {
        if !linkable.contains(&id) && !replaced.contains(&id) {
            let name = names
                .get(&id)
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("Unknown person ({id})"));
            values::replace_person(&mut section.values, id, &name);
            replaced.push(id);
        }
    }
    for sub_section in section.sub_sections.values_mut() {
        replaced.extend(replace_unlinkable_persons(sub_section, linkable, names));
    }
    for child in &mut section.children {
        replaced.extend(replace_unlinkable_persons(child, linkable, names));
    }
    replaced
}

/// Every person referenced by id in the tree
pub fn tree_person_ids(section: &Section) -> Vec<Uuid> {
    let mut ids = person_ids(&section.values);
    for sub_section in section.sub_sections.values() {
        ids.extend(tree_person_ids(sub_section));
    }
    for child in &section.children {
        ids.extend(tree_person_ids(child));
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repositories::{projects, templates, users};
    use crate::storage::project_storage::current::PersonUuidOrString;
    use crate::templates_editor::legacy_template::*;
    use crate::templates_editor::values::instantiate;

    async fn seed_project(pool: &PgPool) -> (Uuid, Uuid) {
        let team = users::ensure_default_team(pool).await.unwrap();
        let project = Uuid::new_v4();
        projects::insert(pool, project, "Old title", None, None, None, team)
            .await
            .unwrap();
        (project, team)
    }

    fn text(value: &str) -> FieldValue {
        FieldValue::Text(value.to_string())
    }

    fn name(name: &str) -> PersonUuidOrString {
        PersonUuidOrString::NameString(name.to_string())
    }

    async fn chapter(pool: &PgPool, project: Uuid, parent: Uuid, after: Option<Uuid>) -> Uuid {
        let layout = legacy_layout();
        let section = instantiate(&layout, SECTION_VIEW).unwrap();
        let mut tx = pool.begin().await.unwrap();
        add_child(&mut tx, project, parent, after, &section)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        section.id
    }

    fn child_ids(tree: &ProjectViews, root: &str) -> Vec<Uuid> {
        tree.0[root].children.iter().map(|c| c.id).collect()
    }

    #[sqlx::test]
    async fn reconcile_creates_the_roots_once(pool: PgPool) -> sqlx::Result<()> {
        let (project, _) = seed_project(&pool).await;
        let layout = legacy_layout();
        assert!(!has_sections(&pool, project).await.unwrap());
        let (_, tree, changed) = reconcile(&pool, project, layout.clone(), || ()).await.unwrap();
        assert!(changed.is_some());
        assert_eq!(tree.0.len(), 3);
        let (_, again, changed) = reconcile(&pool, project, layout.clone(), || ()).await.unwrap();
        assert!(changed.is_none_or(|(_, changes)| changes.is_empty()));
        assert_eq!(tree, again);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_sections")
            .fetch_one(&pool)
            .await?;
        assert_eq!(rows, 3);
        Ok(())
    }

    #[sqlx::test]
    async fn children_keep_their_order_and_docs(pool: PgPool) -> sqlx::Result<()> {
        let (project, _) = seed_project(&pool).await;
        let (_, tree, _) = reconcile(&pool, project, legacy_layout(), || ()).await.unwrap();
        let contents = tree.0[CONTENTS_VIEW].id;
        let a = chapter(&pool, project, contents, None).await;
        let c = chapter(&pool, project, contents, None).await;
        let b = chapter(&pool, project, contents, Some(a)).await;
        let nested = chapter(&pool, project, b, None).await;

        let tree = get_tree(&pool, project).await.unwrap();
        assert_eq!(child_ids(&tree, CONTENTS_VIEW), vec![a, b, c]);
        assert_eq!(tree.0[CONTENTS_VIEW].children[1].children[0].id, nested);

        let docs = all_doc_ids(&pool, project).await.unwrap();
        assert_eq!(docs.len(), 4);
        for doc in &docs {
            assert_eq!(project_of_doc(&pool, *doc).await.unwrap(), Some(project));
        }

        let mut tx = pool.begin().await?;
        let deleted = delete_subtree(&mut tx, project, b).await.unwrap();
        tx.commit().await?;
        assert_eq!(deleted.docs.len(), 2);
        assert_eq!(all_doc_ids(&pool, project).await.unwrap().len(), 2);
        assert_eq!(
            child_ids(&get_tree(&pool, project).await.unwrap(), CONTENTS_VIEW),
            vec![a, c]
        );

        // another project can't touch the sections
        let (other, _) = seed_project(&pool).await;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            delete_subtree(&mut tx, other, a).await,
            Err(DbError::NotFound(_))
        ));
        Ok(())
    }

    #[sqlx::test]
    async fn moves_reject_cycles_and_renormalize(pool: PgPool) -> sqlx::Result<()> {
        let (project, _) = seed_project(&pool).await;
        let (_, tree, _) = reconcile(&pool, project, legacy_layout(), || ()).await.unwrap();
        let contents = tree.0[CONTENTS_VIEW].id;
        let a = chapter(&pool, project, contents, None).await;
        let b = chapter(&pool, project, contents, None).await;
        let c = chapter(&pool, project, contents, None).await;
        let inner = chapter(&pool, project, a, None).await;

        let mut tx = pool.begin().await?;
        lock_project(&mut tx, project).await.unwrap();
        assert!(matches!(
            move_child_of(&mut tx, project, a, inner).await,
            Err(DbError::Conflict(_))
        ));
        assert!(matches!(
            move_after(&mut tx, project, a, a, inner).await,
            Err(DbError::Conflict(_))
        ));
        drop(tx);

        // collapse the gap between a and b, so moving c between them renormalizes
        sqlx::query("UPDATE project_sections SET position = 1000.0000000001 WHERE id = $1")
            .bind(b)
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE project_sections SET position = 1000 WHERE id = $1")
            .bind(a)
            .execute(&pool)
            .await?;
        let mut tx = pool.begin().await?;
        lock_project(&mut tx, project).await.unwrap();
        move_after(&mut tx, project, c, contents, a).await.unwrap();
        tx.commit().await?;
        assert_eq!(
            child_ids(&get_tree(&pool, project).await.unwrap(), CONTENTS_VIEW),
            vec![a, c, b]
        );

        let mut tx = pool.begin().await?;
        lock_project(&mut tx, project).await.unwrap();
        move_child_of(&mut tx, project, b, a).await.unwrap();
        tx.commit().await?;
        let tree = get_tree(&pool, project).await.unwrap();
        assert_eq!(child_ids(&tree, CONTENTS_VIEW), vec![a, c]);
        assert_eq!(
            tree.0[CONTENTS_VIEW].children[0]
                .children
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![b, inner]
        );
        Ok(())
    }

    #[sqlx::test]
    async fn concurrent_writes_of_different_fields_survive(pool: PgPool) -> sqlx::Result<()> {
        let (project, _) = seed_project(&pool).await;
        let layout = legacy_layout();
        let (_, tree, _) = reconcile(&pool, project, layout.clone(), || ()).await.unwrap();
        let metadata = tree.0[METADATA_VIEW].id;

        let mut first = pool.begin().await?;
        let mut second = pool.begin().await?;
        write_values(
            &mut first,
            project,
            metadata,
            &FieldValues(HashMap::from([(SUBTITLE.to_string(), text("Sub"))])),
            &[],
            &layout,
        )
        .await
        .unwrap();
        let pending = tokio::spawn({
            let layout = layout.clone();
            async move {
                write_values(
                    &mut second,
                    project,
                    metadata,
                    &FieldValues(HashMap::from([(SERIES.to_string(), text("Series"))])),
                    &[],
                    &layout,
                )
                .await
                .unwrap();
                second.commit().await.unwrap();
            }
        });
        first.commit().await?;
        pending.await.unwrap();

        let values = get(&pool, project, metadata).await.unwrap().values;
        assert_eq!(values.0[SUBTITLE], text("Sub"));
        assert_eq!(values.0[SERIES], text("Series"));
        Ok(())
    }

    #[sqlx::test]
    async fn sync_title_reads_the_title_field(pool: PgPool) -> sqlx::Result<()> {
        let (project, _) = seed_project(&pool).await;
        let layout = legacy_layout();
        let (_, tree, _) = reconcile(&pool, project, layout.clone(), || ()).await.unwrap();
        // e.g. the title field of the new template, written while another template was set
        sqlx::query("UPDATE project_sections SET field_values = field_values || $2 WHERE id = $1")
            .bind(tree.0[METADATA_VIEW].id)
            .bind(Json(FieldValues(HashMap::from([(
                TITLE.to_string(),
                text("Other title"),
            )]))))
            .execute(&pool)
            .await?;

        let mut conn = pool.acquire().await?;
        sync_title(&mut conn, project, &layout).await.unwrap();
        assert_eq!(
            projects::get_title(&pool, project).await.unwrap(),
            "Other title"
        );

        // an empty title field keeps the title
        sqlx::query("UPDATE project_sections SET field_values = field_values - $2 WHERE id = $1")
            .bind(tree.0[METADATA_VIEW].id)
            .bind(TITLE)
            .execute(&pool)
            .await?;
        sync_title(&mut conn, project, &layout).await.unwrap();
        assert_eq!(
            projects::get_title(&pool, project).await.unwrap(),
            "Other title"
        );
        // and the title field that was never filled gets it
        let row = get(&mut *conn, project, tree.0[METADATA_VIEW].id)
            .await
            .unwrap();
        assert_eq!(row.values.0[TITLE], text("Other title"));
        Ok(())
    }

    #[sqlx::test]
    async fn top_level_fields_are_looked_up_in_the_projects_layout(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let (project, _) = seed_project(&pool).await;
        let (_, tree, _) = reconcile(&pool, project, legacy_layout(), || ()).await.unwrap();
        let metadata = tree.0[METADATA_VIEW].id;
        let fields = top_level_fields(&pool, project, metadata).await.unwrap();
        assert!(fields.iter().any(|field| field == TITLE));
        assert!(!fields.iter().any(|field| field == "nope"));
        let (other, _) = seed_project(&pool).await;
        assert!(matches!(
            top_level_fields(&pool, other, metadata).await,
            Err(DbError::NotFound(_))
        ));
        Ok(())
    }

    #[sqlx::test]
    async fn moving_the_title_field_updates_the_titles(pool: PgPool) -> sqlx::Result<()> {
        let (project, team) = seed_project(&pool).await;
        let old = legacy_layout();
        let template = templates::insert(&pool, team, "Book", "").await.unwrap();
        templates::set_layout(&pool, template, &old).await.unwrap();
        projects::update_template(&pool, project, Some(template))
            .await
            .unwrap();
        let (_, tree, _) = reconcile(&pool, project, old.clone(), || ()).await.unwrap();
        sqlx::query("UPDATE project_sections SET field_values = field_values || $2 WHERE id = $1")
            .bind(tree.0[METADATA_VIEW].id)
            .bind(Json(FieldValues(HashMap::from([(
                SUBTITLE.to_string(),
                text("Subtitle"),
            )]))))
            .execute(&pool)
            .await?;

        // the title stays where it was: nothing to do
        let changed = template_layout_changed(&pool, template, &old, &old)
            .await
            .unwrap();
        assert!(changed.is_empty(), "the layout didn't change");
        assert_eq!(
            projects::get_title(&pool, project).await.unwrap(),
            "Old title"
        );

        let mut new = old.clone();
        let metadata = new
            .views
            .iter_mut()
            .find(|view| view.name == METADATA_VIEW)
            .unwrap();
        for field in &mut metadata.fields {
            match field.name.as_str() {
                TITLE => field.role = None,
                SUBTITLE => field.role = Some(FieldRole::Title),
                _ => {}
            }
        }
        let changed = template_layout_changed(&pool, template, &old, &new)
            .await
            .unwrap();
        assert_eq!(changed, vec![project]);
        assert_eq!(
            projects::get_title(&pool, project).await.unwrap(),
            "Subtitle"
        );
        Ok(())
    }

    #[sqlx::test]
    async fn title_and_persons_are_kept_in_sync(pool: PgPool) -> sqlx::Result<()> {
        let (project, team) = seed_project(&pool).await;
        let layout = legacy_layout();
        let (_, tree, _) = reconcile(&pool, project, layout.clone(), || ()).await.unwrap();
        let metadata = tree.0[METADATA_VIEW].id;
        let person: Uuid = sqlx::query_scalar(
            "INSERT INTO persons (last_names, owner_team_id) VALUES ('Lovelace', $1) RETURNING id",
        )
        .bind(team)
        .fetch_one(&pool)
        .await?;

        let mut tx = pool.begin().await?;
        write_values(
            &mut tx,
            project,
            metadata,
            &FieldValues(HashMap::from([
                (TITLE.to_string(), text("New title")),
                (
                    AUTHORS.to_string(),
                    FieldValue::Persons(vec![PersonUuidOrString::PersonUuid(person), name("Jane")]),
                ),
            ])),
            &[],
            &layout,
        )
        .await
        .unwrap();
        tx.commit().await?;
        assert_eq!(
            projects::get_title(&pool, project).await.unwrap(),
            "New title"
        );
        let links: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM project_section_persons WHERE person_id = $1")
                .bind(person)
                .fetch_one(&pool)
                .await?;
        assert_eq!(links, 1);

        // a referenced person can't be deleted
        assert!(
            sqlx::query("DELETE FROM persons WHERE id = $1")
                .bind(person)
                .execute(&pool)
                .await
                .is_err()
        );

        // removing the title keeps the name the project is known by
        let mut tx = pool.begin().await?;
        write_values(
            &mut tx,
            project,
            metadata,
            &FieldValues::default(),
            &[TITLE.to_string()],
            &layout,
        )
        .await
        .unwrap();
        tx.commit().await?;
        assert_eq!(
            projects::get_title(&pool, project).await.unwrap(),
            "New title"
        );

        // titles of sections other than the project's don't change the project title
        let contents = tree.0[CONTENTS_VIEW].id;
        let chapter = chapter(&pool, project, contents, None).await;
        let mut tx = pool.begin().await?;
        write_values(
            &mut tx,
            project,
            chapter,
            &FieldValues(HashMap::from([(TITLE.to_string(), text("Chapter"))])),
            &[],
            &layout,
        )
        .await
        .unwrap();
        write_values(
            &mut tx,
            project,
            metadata,
            &FieldValues::default(),
            &[AUTHORS.to_string()],
            &layout,
        )
        .await
        .unwrap();
        tx.commit().await?;
        assert_eq!(
            projects::get_title(&pool, project).await.unwrap(),
            "New title"
        );
        sqlx::query("DELETE FROM persons WHERE id = $1")
            .bind(person)
            .execute(&pool)
            .await?;

        // deleting the project removes everything
        projects::delete(&pool, project).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_sections")
            .fetch_one(&pool)
            .await?;
        assert_eq!(rows, 0);
        Ok(())
    }

    #[sqlx::test]
    async fn deleting_a_project_with_its_own_persons_works(pool: PgPool) -> sqlx::Result<()> {
        let (project, _) = seed_project(&pool).await;
        let layout = legacy_layout();
        let (_, tree, _) = reconcile(&pool, project, layout.clone(), || ()).await.unwrap();
        let person: Uuid = sqlx::query_scalar(
            "INSERT INTO persons (last_names, project_id) VALUES ('Local', $1) RETURNING id",
        )
        .bind(project)
        .fetch_one(&pool)
        .await?;
        let mut tx = pool.begin().await?;
        write_values(
            &mut tx,
            project,
            tree.0[METADATA_VIEW].id,
            &FieldValues(HashMap::from([(
                AUTHORS.to_string(),
                FieldValue::Persons(vec![PersonUuidOrString::PersonUuid(person)]),
            )])),
            &[],
            &layout,
        )
        .await
        .unwrap();
        tx.commit().await?;
        projects::delete(&pool, project).await.unwrap();
        Ok(())
    }

    #[sqlx::test]
    async fn deleting_a_team_with_linked_persons_works(pool: PgPool) -> sqlx::Result<()> {
        let team: Uuid =
            sqlx::query_scalar("INSERT INTO teams (name) VALUES ('Gone') RETURNING id")
                .fetch_one(&pool)
                .await?;
        let project = Uuid::new_v4();
        projects::insert(&pool, project, "Book", None, None, None, team)
            .await
            .unwrap();
        let layout = legacy_layout();
        let (_, tree, _) = reconcile(&pool, project, layout.clone(), || ()).await.unwrap();
        let person: Uuid = sqlx::query_scalar(
            "INSERT INTO persons (last_names, owner_team_id) VALUES ('Team person', $1) RETURNING id",
        )
        .bind(team)
        .fetch_one(&pool)
        .await?;
        let mut tx = pool.begin().await?;
        write_values(
            &mut tx,
            project,
            tree.0[METADATA_VIEW].id,
            &FieldValues(HashMap::from([(
                AUTHORS.to_string(),
                FieldValue::Persons(vec![PersonUuidOrString::PersonUuid(person)]),
            )])),
            &[],
            &layout,
        )
        .await
        .unwrap();
        tx.commit().await?;

        crate::db::repositories::teams::delete(&pool, team)
            .await
            .unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_section_persons")
            .fetch_one(&pool)
            .await?;
        assert_eq!(rows, 0);
        Ok(())
    }

    #[test]
    fn replaces_unlinkable_persons() {
        let layout = legacy_layout();
        let kept = Uuid::new_v4();
        let missing = Uuid::new_v4();
        let foreign = Uuid::new_v4();
        let mut section = instantiate(&layout, CONTENTS_VIEW).unwrap();
        let mut child = instantiate(&layout, SECTION_VIEW).unwrap();
        child.values.0.insert(
            AUTHORS.to_string(),
            FieldValue::Persons(vec![
                PersonUuidOrString::PersonUuid(kept),
                PersonUuidOrString::PersonUuid(missing),
                PersonUuidOrString::PersonUuid(foreign),
            ]),
        );
        section.children.push(child);
        let names = HashMap::from([(foreign, "Other Team".to_string())]);
        assert_eq!(
            replace_unlinkable_persons(&mut section, &HashSet::from([kept]), &names),
            vec![missing, foreign]
        );
        assert_eq!(tree_person_ids(&section), vec![kept]);
        assert_eq!(
            section.children[0].values.0[AUTHORS],
            FieldValue::Persons(vec![
                PersonUuidOrString::PersonUuid(kept),
                PersonUuidOrString::NameString(format!("Unknown person ({missing})")),
                PersonUuidOrString::NameString("Other Team".to_string()),
            ])
        );
    }
}
