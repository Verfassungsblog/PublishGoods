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
use std::collections::HashMap;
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
    #[serde(skip)]
    pub position: f64,
    #[sqlx(rename = "field_values", json)]
    pub values: FieldValues,
}

impl StoredSection {
    pub fn is_child(&self) -> bool {
        self.slot.is_none()
    }
}

/// `SELECT` of a [`StoredSection`], followed by `$rest`
macro_rules! select_section {
    ($rest:literal) => {
        concat!(
            "SELECT id, parent_id, slot, view, position, field_values FROM project_sections ",
            $rest
        )
    };
}

/// The layout of a project's template, or the [`legacy_layout`] if it has no template.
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
    match layout {
        None => Err(DbError::NotFound("project")),
        Some((Some(Json(layout)),)) => Ok(layout),
        // no template, or a template not migrated yet
        Some((None,)) => Ok(legacy_layout()),
    }
}

/// Whether the project has any sections (i.e. has been created or migrated as v2 project)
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

/// Every section row of the project, children ordered by position
pub async fn get_rows<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
) -> Result<Vec<StoredSection>, DbError> {
    Ok(sqlx::query_as(select_section!(
        "WHERE project_id = $1 ORDER BY position, created_at, id"
    ))
    .bind(project_id)
    .fetch_all(exec)
    .await?)
}

/// One section row, scoped to the project
pub async fn get<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
    id: Uuid,
) -> Result<StoredSection, DbError> {
    sqlx::query_as(select_section!("WHERE project_id = $1 AND id = $2"))
        .bind(project_id)
        .bind(id)
        .fetch_optional(exec)
        .await?
        .ok_or(DbError::NotFound("section"))
}

/// The whole content of the project
pub async fn get_tree<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
) -> Result<ProjectViews, DbError> {
    Ok(build_tree(get_rows(exec, project_id).await?))
}

/// Assembles rows (ordered by position) into the tree. Rows whose parent is missing can't
/// exist (foreign key), rows on a cycle are left out.
pub fn build_tree(rows: Vec<StoredSection>) -> ProjectViews {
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
    ProjectViews(
        roots
            .into_iter()
            .filter_map(|row| Some((row.slot.clone()?, build(row, &mut by_parent))))
            .collect(),
    )
}

/// Inserts `section` with its whole subtree. `slot` must be set for root and sub sections,
/// `position` is only used for children.
pub async fn insert_tree(
    conn: &mut PgConnection,
    project_id: Uuid,
    parent_id: Option<Uuid>,
    slot: Option<&str>,
    position: f64,
    section: &Section,
) -> Result<(), DbError> {
    // iterative, so the future doesn't have to be boxed for recursion
    let mut stack = vec![(parent_id, slot.map(str::to_string), position, section)];
    while let Some((parent_id, slot, position, section)) = stack.pop() {
        sqlx::query(
            "INSERT INTO project_sections (id, project_id, parent_id, slot, view, position, field_values)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(section.id)
        .bind(project_id)
        .bind(parent_id)
        .bind(&slot)
        .bind(&section.view)
        .bind(position)
        .bind(Json(&section.values))
        .execute(&mut *conn)
        .await?;
        sync_refs(conn, project_id, section.id, &section.values).await?;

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
    Ok(())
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
    if let Some(root) = layout
        .root_views
        .iter()
        .find(|root| values::role_field(layout, root, FieldRole::Title).is_some())
    {
        let field = values::role_field(layout, root, FieldRole::Title).expect("found above");
        if let Some(section) = tree.0.get_mut(root) {
            field.set(section, FieldValue::Text(title.to_string()));
        }
    }
    for (slot, section) in &tree.0 {
        insert_tree(conn, project_id, None, Some(slot), 0.0, section).await?;
    }
    Ok(tree)
}

/// Rewrites the side tables of a section from its values
async fn sync_refs(
    conn: &mut PgConnection,
    project_id: Uuid,
    section_id: Uuid,
    values: &FieldValues,
) -> Result<(), DbError> {
    let refs = values::collect_refs(values);
    sqlx::query("DELETE FROM project_section_persons WHERE section_id = $1")
        .bind(section_id)
        .execute(&mut *conn)
        .await?;
    if !refs.persons.is_empty() {
        let (ids, paths): (Vec<Uuid>, Vec<String>) = refs.persons.into_iter().unzip();
        sqlx::query(
            "INSERT INTO project_section_persons (section_id, person_id, field_path)
             SELECT $1, * FROM UNNEST($2::uuid[], $3::text[])",
        )
        .bind(section_id)
        .bind(&ids)
        .bind(&paths)
        .execute(&mut *conn)
        .await?;
    }

    sqlx::query("DELETE FROM project_section_docs WHERE section_id = $1")
        .bind(section_id)
        .execute(&mut *conn)
        .await?;
    if !refs.docs.is_empty() {
        let (ids, paths): (Vec<Uuid>, Vec<String>) = refs.docs.into_iter().unzip();
        sqlx::query(
            "INSERT INTO project_section_docs (doc_id, section_id, project_id, field_path)
             SELECT d, $1, $2, p FROM UNNEST($3::uuid[], $4::text[]) AS t(d, p)",
        )
        .bind(section_id)
        .bind(project_id)
        .bind(&ids)
        .bind(&paths)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Sets the top level fields in `set` and removes the ones in `remove`, merging into the stored
/// values in SQL. Values are not validated here (see `values::validate_value`). Returns the new
/// values.
///
/// If the change touches the field with the `Title` role of the first root view that has one,
/// `projects.title` is updated as well (it is a cache for the dashboard, person usage and export
/// file names).
pub async fn write_values(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
    set: &FieldValues,
    remove: &[String],
    layout: &TemplateLayout,
) -> Result<FieldValues, DbError> {
    let row: Option<(Json<FieldValues>, String)> = sqlx::query_as(
        "UPDATE project_sections SET field_values = (field_values || $3) - $4::text[], updated_at = now()
         WHERE project_id = $1 AND id = $2
         RETURNING field_values, view",
    )
    .bind(project_id)
    .bind(id)
    .bind(Json(set))
    .bind(remove)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((Json(values), view)) = row else {
        return Err(DbError::NotFound("section"));
    };
    sync_refs(conn, project_id, id, &values).await?;

    if let Some((title_view, title)) = title_field(layout) {
        let top = &title.field_path[0];
        if view == title_view
            && (set.0.contains_key(top) || remove.contains(top))
            && title_section(conn, project_id, layout).await? == Some(id)
        {
            let section = Section {
                id,
                view,
                values: values.clone(),
                sub_sections: HashMap::new(),
                children: vec![],
            };
            let mut probe = title.clone();
            probe.sub_path.clear();
            let text = match probe.get(&section) {
                Some(FieldValue::Text(text)) => text.clone(),
                _ => String::new(),
            };
            sqlx::query("UPDATE projects SET title = $2 WHERE id = $1")
                .bind(project_id)
                .bind(text)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(values)
}

/// The view holding the title of the project (the `Title` role of the first root view that has
/// one, possibly in a sub view) and where to find it
fn title_field(layout: &TemplateLayout) -> Option<(String, values::RoleField<'_>)> {
    layout.root_views.iter().find_map(|root| {
        let field = values::role_field(layout, root, FieldRole::Title)?;
        let view = field.sub_path.last().unwrap_or(root).clone();
        Some((view, field))
    })
}

/// Id of the section holding the project title, see [`title_field`]
async fn title_section(
    conn: &mut PgConnection,
    project_id: Uuid,
    layout: &TemplateLayout,
) -> Result<Option<Uuid>, DbError> {
    let Some(root) = layout
        .root_views
        .iter()
        .find(|root| values::role_field(layout, root, FieldRole::Title).is_some())
    else {
        return Ok(None);
    };
    let field = values::role_field(layout, root, FieldRole::Title).expect("found above");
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
    for attempt in 0..2 {
        let after_position: f64 = sqlx::query_scalar(
            "SELECT position FROM project_sections
             WHERE project_id = $1 AND parent_id = $2 AND id = $3 AND slot IS NULL",
        )
        .bind(project_id)
        .bind(parent_id)
        .bind(after)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DbError::NotFound("section"))?;
        let next: Option<f64> = sqlx::query_scalar(
            "SELECT position FROM project_sections
             WHERE parent_id = $1 AND slot IS NULL AND position > $2 AND id IS DISTINCT FROM $3
             ORDER BY position LIMIT 1",
        )
        .bind(parent_id)
        .bind(after_position)
        .bind(moving)
        .fetch_optional(&mut *conn)
        .await?;
        match next {
            None => return Ok(after_position + POSITION_GAP),
            Some(next) if next - after_position >= 1e-6 || attempt == 1 => {
                return Ok((after_position + next) / 2.0);
            }
            Some(_) => renormalize_children(conn, parent_id).await?,
        }
    }
    unreachable!("returns in the second attempt")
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

/// Deletes a section with its subtree, returns the ids of the deleted yrs documents, whose files
/// the caller has to delete.
pub async fn delete_subtree(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
) -> Result<Vec<Uuid>, DbError> {
    let docs: Vec<Uuid> = sqlx::query_scalar(
        "WITH RECURSIVE subtree AS (
             SELECT id FROM project_sections WHERE id = $1 AND project_id = $2
             UNION ALL
             SELECT s.id FROM project_sections s JOIN subtree t ON s.parent_id = t.id
         )
         SELECT d.doc_id FROM project_section_docs d JOIN subtree t ON d.section_id = t.id",
    )
    .bind(id)
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await?;
    let result = sqlx::query("DELETE FROM project_sections WHERE id = $1 AND project_id = $2")
        .bind(id)
        .bind(project_id)
        .execute(&mut *conn)
        .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound("section"));
    }
    Ok(docs)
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

/// Moves the child `id` to `new_parent` at `position`, rejecting moves into its own subtree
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

/// Moves the child `id` directly after the child `after` (into `after`'s parent). The caller
/// checks that the parent accepts the view.
pub async fn move_after(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
    after: Uuid,
) -> Result<(), DbError> {
    let after_row = get(&mut *conn, project_id, after).await?;
    let (Some(parent_id), None) = (after_row.parent_id, &after_row.slot) else {
        return Err(DbError::Conflict(
            "sections can only be moved next to children".to_string(),
        ));
    };
    if id == after {
        return Ok(());
    }
    lock_children(conn, parent_id).await?;
    let position = position_after(conn, project_id, parent_id, after, Some(id)).await?;
    move_to(conn, project_id, id, parent_id, position).await
}

/// Moves the child `id` to become the first child of `parent_id`. The caller checks that the
/// parent accepts the view.
pub async fn move_child_of(
    conn: &mut PgConnection,
    project_id: Uuid,
    id: Uuid,
    parent_id: Uuid,
) -> Result<(), DbError> {
    get(&mut *conn, project_id, parent_id).await?;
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

/// All yrs documents of the project, e.g. to delete their files with the project
pub async fn all_doc_ids<'e>(
    exec: impl PgExecutor<'e>,
    project_id: Uuid,
) -> Result<Vec<Uuid>, DbError> {
    Ok(
        sqlx::query_scalar("SELECT doc_id FROM project_section_docs WHERE project_id = $1")
            .bind(project_id)
            .fetch_all(exec)
            .await?,
    )
}

/// Adds what the layout requires but the project lacks (see [`values::reconcile`]) and returns
/// the complete tree. Only locks and writes if something is missing.
pub async fn reconcile(
    pool: &PgPool,
    project_id: Uuid,
    layout: &TemplateLayout,
) -> Result<ProjectViews, DbError> {
    let mut tree = get_tree(pool, project_id).await?;
    if values::reconcile(layout, &mut tree.clone()).is_empty() {
        return Ok(tree);
    }

    let mut tx = pool.begin().await?;
    lock_project(&mut tx, project_id).await?;
    tree = get_tree(&mut *tx, project_id).await?;
    let changes = values::reconcile(layout, &mut tree);
    apply_reconciled(&mut tx, project_id, &changes, layout).await?;
    tx.commit().await?;
    Ok(tree)
}

/// Locks the project row until the end of the transaction, `NotFound` if it doesn't exist
pub async fn lock_project(conn: &mut PgConnection, project_id: Uuid) -> Result<(), DbError> {
    sqlx::query("SELECT 1 FROM projects WHERE id = $1 FOR UPDATE")
        .bind(project_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DbError::NotFound("project"))?;
    Ok(())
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
            Reconciled::Field {
                section_id,
                field,
                value,
            } => {
                let set = FieldValues(HashMap::from([(field.clone(), value.clone())]));
                write_values(conn, project_id, *section_id, &set, &[], layout).await?;
            }
        }
    }
    Ok(())
}

/// Ids of the persons in `ids` that exist
pub async fn existing_persons<'e>(
    exec: impl PgExecutor<'e>,
    ids: &[Uuid],
) -> Result<Vec<Uuid>, DbError> {
    Ok(
        sqlx::query_scalar("SELECT id FROM persons WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(exec)
            .await?,
    )
}

/// Every person referenced in `values` (recursively), for callers that resolve them
pub fn person_ids(values: &FieldValues) -> Vec<Uuid> {
    values::collect_refs(values)
        .persons
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// Replaces references to persons not in `existing` with a name, as a person row can be missing
/// in data migrated from before the foreign keys. Returns the replaced ids.
pub fn replace_missing_persons(section: &mut Section, existing: &[Uuid]) -> Vec<Uuid> {
    let mut replaced = Vec::new();
    for id in person_ids(&section.values) {
        if !existing.contains(&id) && !replaced.contains(&id) {
            values::replace_person(&mut section.values, id, &format!("Unknown person ({id})"));
            replaced.push(id);
        }
    }
    for sub_section in section.sub_sections.values_mut() {
        replaced.extend(replace_missing_persons(sub_section, existing));
    }
    for child in &mut section.children {
        replaced.extend(replace_missing_persons(child, existing));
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
    use crate::db::repositories::{projects, users};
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
        let tree = reconcile(&pool, project, &layout).await.unwrap();
        assert_eq!(tree.0.len(), 3);
        let again = reconcile(&pool, project, &layout).await.unwrap();
        assert_eq!(tree, again);
        assert_eq!(get_rows(&pool, project).await.unwrap().len(), 3);
        Ok(())
    }

    #[sqlx::test]
    async fn children_keep_their_order_and_docs(pool: PgPool) -> sqlx::Result<()> {
        let (project, _) = seed_project(&pool).await;
        let tree = reconcile(&pool, project, &legacy_layout()).await.unwrap();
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
        assert_eq!(deleted.len(), 2);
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
        let tree = reconcile(&pool, project, &legacy_layout()).await.unwrap();
        let contents = tree.0[CONTENTS_VIEW].id;
        let a = chapter(&pool, project, contents, None).await;
        let b = chapter(&pool, project, contents, None).await;
        let c = chapter(&pool, project, contents, None).await;
        let inner = chapter(&pool, project, a, None).await;

        let mut tx = pool.begin().await?;
        assert!(matches!(
            move_child_of(&mut tx, project, a, inner).await,
            Err(DbError::Conflict(_))
        ));
        assert!(matches!(
            move_after(&mut tx, project, a, inner).await,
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
        move_after(&mut tx, project, c, a).await.unwrap();
        tx.commit().await?;
        assert_eq!(
            child_ids(&get_tree(&pool, project).await.unwrap(), CONTENTS_VIEW),
            vec![a, c, b]
        );

        let mut tx = pool.begin().await?;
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
        let tree = reconcile(&pool, project, &layout).await.unwrap();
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
    async fn title_and_persons_are_kept_in_sync(pool: PgPool) -> sqlx::Result<()> {
        let (project, team) = seed_project(&pool).await;
        let layout = legacy_layout();
        let tree = reconcile(&pool, project, &layout).await.unwrap();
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
        let tree = reconcile(&pool, project, &layout).await.unwrap();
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
        let tree = reconcile(&pool, project, &layout).await.unwrap();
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
    fn replaces_missing_persons() {
        let layout = legacy_layout();
        let kept = Uuid::new_v4();
        let missing = Uuid::new_v4();
        let mut section = instantiate(&layout, CONTENTS_VIEW).unwrap();
        let mut child = instantiate(&layout, SECTION_VIEW).unwrap();
        child.values.0.insert(
            AUTHORS.to_string(),
            FieldValue::Persons(vec![
                PersonUuidOrString::PersonUuid(kept),
                PersonUuidOrString::PersonUuid(missing),
            ]),
        );
        section.children.push(child);
        assert_eq!(
            replace_missing_persons(&mut section, &[kept]),
            vec![missing]
        );
        assert_eq!(tree_person_ids(&section), vec![kept]);
    }
}
