//! `sections` / `persons_sections`: the section tree of projects from before the v2 cutover.
//! Read only since then (by `db::template_v2_migration`); the content of projects is stored in
//! `project_sections`, see `db::repositories::project_sections`. The writers are only kept for
//! tests seeding the legacy tables.
//!
//! `Section`/`SectionMetadata` (= `SectionV6`/`SectionMetadataV6`) implement `sqlx::FromRow`
//! directly (see their impls in `storage::project_storage::sections::current`) — a fetched
//! `Section` always has `sub_sections: vec![]`, `content: vec![]`, and empty
//! `metadata.authors`/`metadata.editors`, since a section's tree shape comes from multiple
//! rows, its author/editor list comes from a join, and its CRDT `content` never lives in
//! Postgres at all (stays on the filesystem, see `src/db/section_content.rs`). [`fetch_rows`]
//! fills in the tree shape via [`build_tree`] and [`fetch_links`] fills in authors/editors.
//! Because `FromRow` (not the compile-time-checked `query_as!` macro) is
//! what consumes these impls, the section-tree read query is runtime-checked.
//!
//! Known schema gap (inherited, not introduced here): `SectionMetadata.last_changed` has no
//! backing column (the migration that defined this schema already drops it, see
//! `db::data_migration::migrate_section`) — it always round-trips as `None`.

use super::DbError;
use crate::storage::project_storage::current::PersonUuidOrString;
use crate::storage::project_storage::sections::Section;
use sqlx::{FromRow, PgPool, Row};
use std::collections::HashMap;
use uuid::Uuid;
// used by the writers of the legacy tables, which only tests need
#[cfg(test)]
use crate::settings::Settings;
#[cfg(test)]
use sqlx::types::JsonValue;
#[cfg(test)]
use sqlx::{Postgres, Transaction};
#[cfg(test)]
use vb_exchange::projects::Identifier;

/// Recursively assembles flat `(parent_id, Section)` rows plus per-section author/editor
/// `links` into a nested `Vec<Section>`, filling in `sub_sections` and
/// `metadata.authors`/`metadata.editors` along the way.
fn build_tree(
    parent: Option<Uuid>,
    rows: &[(Option<Uuid>, Section)],
    links: &HashMap<Uuid, (Vec<PersonUuidOrString>, Vec<PersonUuidOrString>)>,
) -> Vec<Section> {
    rows.iter()
        .filter(|(row_parent, _)| *row_parent == parent)
        .map(|(_, section)| {
            let id = section
                .id
                .expect("a section fetched from the DB always has an id");
            let (authors, editors) = links.get(&id).cloned().unwrap_or_default();
            let mut section = section.clone();
            section.metadata.authors = authors;
            section.metadata.editors = editors;
            section.sub_sections = build_tree(Some(id), rows, links);
            section
        })
        .collect()
}

/// Fetches every section row for a project, paired with its `parent_section` id, ordered
/// by `position`, ready for [`build_tree`] to assemble.
async fn fetch_rows(
    pool: &PgPool,
    project_id: Uuid,
) -> Result<Vec<(Option<Uuid>, Section)>, DbError> {
    let rows = sqlx::query(
        r#"SELECT id, parent_section, visible_in_toc, css_classes, title,
                  toc_title_subtitle_override, subtitle, web_url, publish_date, language,
                  custom_fields, identifiers
           FROM sections WHERE project_id = $1
           ORDER BY position"#,
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;

    let mut result = Vec::with_capacity(rows.len());
    for row in &rows {
        let parent_section: Option<Uuid> = row.try_get("parent_section")?;
        result.push((parent_section, Section::from_row(row)?));
    }
    Ok(result)
}

/// Loads every section's author/editor links for a project from `persons_sections`, keyed
/// by section id.
async fn fetch_links(
    pool: &PgPool,
    project_id: Uuid,
) -> Result<HashMap<Uuid, (Vec<PersonUuidOrString>, Vec<PersonUuidOrString>)>, DbError> {
    let rows = sqlx::query!(
        "SELECT ps.section_id, ps.role, ps.person_id, ps.name
         FROM persons_sections ps JOIN sections s ON ps.section_id = s.id
         WHERE s.project_id = $1
         ORDER BY ps.position",
        project_id
    )
    .fetch_all(pool)
    .await?;

    let mut links: HashMap<Uuid, (Vec<PersonUuidOrString>, Vec<PersonUuidOrString>)> =
        HashMap::new();
    for row in rows {
        let person = match row.person_id {
            Some(id) => PersonUuidOrString::PersonUuid(id),
            None => PersonUuidOrString::NameString(row.name.unwrap_or_default()),
        };
        let entry = links.entry(row.section_id).or_default();
        match row.role.as_str() {
            "author" => entry.0.push(person),
            "editor" => entry.1.push(person),
            _ => {}
        }
    }
    Ok(links)
}

/// Fetches every section for `project_id` and assembles them into the root-level `Vec<Section>`
/// tree shape, same ordering semantics as the old in-memory `Vec`-of-`Section` (children sorted
/// by `position`, recursively). `content` is always empty (see module docs).
pub async fn get_tree_for_project(
    pool: &PgPool,
    project_id: Uuid,
) -> Result<Vec<Section>, DbError> {
    let rows = fetch_rows(pool, project_id).await?;
    let links = fetch_links(pool, project_id).await?;
    Ok(build_tree(None, &rows, &links))
}

/// Only used by tests seeding the legacy tables (read only since the v2 cutover)
#[cfg(test)]
/// Replaces a section's author/editor links (delete-then-reinsert).
async fn replace_persons(
    tx: &mut Transaction<'_, Postgres>,
    section_id: Uuid,
    authors: &[PersonUuidOrString],
    editors: &[PersonUuidOrString],
) -> Result<(), DbError> {
    sqlx::query!(
        "DELETE FROM persons_sections WHERE section_id = $1",
        section_id
    )
    .execute(&mut **tx)
    .await?;
    insert_persons(tx, section_id, authors, "author").await?;
    insert_persons(tx, section_id, editors, "editor").await?;
    Ok(())
}

/// Only used by tests seeding the legacy tables (read only since the v2 cutover)
#[cfg(test)]
/// Inserts `people` as `persons_sections` rows under `role`, preserving list order via
/// the `position` column.
async fn insert_persons(
    tx: &mut Transaction<'_, Postgres>,
    section_id: Uuid,
    people: &[PersonUuidOrString],
    role: &str,
) -> Result<(), DbError> {
    for (index, person) in people.iter().enumerate() {
        let (person_id, name) = match person {
            PersonUuidOrString::PersonUuid(id) => (Some(*id), None),
            PersonUuidOrString::NameString(name) => (None, Some(name.clone())),
        };
        sqlx::query!(
            "INSERT INTO persons_sections (person_id, name, section_id, role, position) VALUES ($1, $2, $3, $4, $5)",
            person_id,
            name,
            section_id,
            role,
            index as f64
        )
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Only used by tests seeding the legacy tables (read only since the v2 cutover)
#[cfg(test)]
/// Inserts `section` (its `id` must already be assigned by the caller, matching today's API
/// convention) as a new row appended after the last existing sibling under `parent_section`
/// (`None` = root level). If `section.content` is non-empty (e.g. sections produced by import,
/// which carry real CRDT bytes — unlike editor-created sections, which start empty), it's
/// written to the filesystem via [`crate::db::section_content`] while the DB transaction is
/// still open, so a filesystem failure rolls the row back instead of leaving an orphaned,
/// content-less section. Any `section.sub_sections` are inserted recursively afterward, under
/// the newly created row, assigning ids to children that don't already have one.
#[async_recursion::async_recursion]
pub async fn insert_at_end(
    pool: &PgPool,
    settings: &Settings,
    project_id: Uuid,
    parent_section: Option<Uuid>,
    section: &Section,
) -> Result<(), DbError> {
    let id = section
        .id
        .ok_or(DbError::Conflict("section id must be assigned".to_string()))?;
    let mut tx = pool.begin().await?;

    // Serializes concurrent inserts under the same (project, parent) pair so the
    // MAX(position) read below can't race with another transaction computing the same
    // "next" position — the lock is released automatically at commit/rollback.
    let lock_key = format!(
        "insert_at_end:{}:{}",
        project_id,
        parent_section.map(|p| p.to_string()).unwrap_or_default()
    );
    sqlx::query!(
        "SELECT pg_advisory_xact_lock(hashtext($1)::bigint)",
        lock_key
    )
    .execute(&mut *tx)
    .await?;

    let position: f64 = sqlx::query_scalar!(
        r#"SELECT COALESCE(MAX(position), 0) + 1000.0 as "position!" FROM sections
           WHERE project_id = $1 AND parent_section IS NOT DISTINCT FROM $2"#,
        project_id,
        parent_section
    )
    .fetch_one(&mut *tx)
    .await?;

    let m = &section.metadata;
    sqlx::query!(
        r#"INSERT INTO sections (
            id, project_id, parent_section, position, visible_in_toc, css_classes,
            title, toc_title_subtitle_override, subtitle, web_url, publish_date, language,
            custom_fields, identifiers
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)"#,
        id,
        project_id,
        parent_section,
        position,
        section.visible_in_toc,
        &section.css_classes,
        m.title,
        m.toc_title_subtitle_override,
        m.subtitle,
        m.web_url,
        m.published,
        m.lang.map(|l| l.as_tag().to_string()),
        sqlx::types::Json(&m.custom_fields) as sqlx::types::Json<&HashMap<String, JsonValue>>,
        sqlx::types::Json(&m.identifiers) as sqlx::types::Json<&Vec<Identifier>>,
    )
    .execute(&mut *tx)
    .await?;

    replace_persons(&mut tx, id, &m.authors, &m.editors).await?;

    if !section.content.is_empty() {
        crate::db::section_content::write(settings, id, &section.content).await?;
    }

    tx.commit().await?;

    for child in &section.sub_sections {
        let mut child = child.clone();
        if child.id.is_none() {
            child.id = Some(Uuid::new_v4());
        }
        insert_at_end(pool, settings, project_id, Some(id), &child).await?;
    }

    Ok(())
}

/// Only used by tests seeding the legacy tables (read only since the v2 cutover)
#[cfg(test)]
/// Overwrites a section's metadata/css_classes/visible_in_toc in place (matches the old
/// `*section = new_section_data` whole-struct writeback). Does not touch the tree position or
/// the CRDT content file.
pub async fn update_metadata(
    pool: &PgPool,
    section_id: Uuid,
    section: &Section,
) -> Result<(), DbError> {
    let mut tx = pool.begin().await?;
    let m = &section.metadata;

    let result = sqlx::query!(
        r#"UPDATE sections SET
            visible_in_toc = $2, css_classes = $3, title = $4, toc_title_subtitle_override = $5,
            subtitle = $6, web_url = $7, publish_date = $8, language = $9,
            custom_fields = $10, identifiers = $11
           WHERE id = $1"#,
        section_id,
        section.visible_in_toc,
        &section.css_classes,
        m.title,
        m.toc_title_subtitle_override,
        m.subtitle,
        m.web_url,
        m.published,
        m.lang.map(|l| l.as_tag().to_string()),
        sqlx::types::Json(&m.custom_fields) as sqlx::types::Json<&HashMap<String, JsonValue>>,
        sqlx::types::Json(&m.identifiers) as sqlx::types::Json<&Vec<Identifier>>,
    )
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound("section"));
    }

    replace_persons(&mut tx, section_id, &m.authors, &m.editors).await?;

    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repositories::users;
    use crate::settings::ExportServer;
    use crate::storage::project_storage::sections::SectionMetadata;

    fn dummy_settings() -> Settings {
        Settings {
            app_title: "test".to_string(),
            project_cache_time: 0,
            data_path: "/tmp".to_string(),
            database_max_connections: 1,
            file_lock_timeout: 0,
            backup_to_file_interval: 0,
            max_connections_to_rendering_server: 0,
            max_import_threads: 0,
            export_servers: vec![ExportServer {
                hostname: "".to_string(),
                port: 0,
                domain_name: "".to_string(),
            }],
            ..crate::session::login::integration_tests::test_settings()
        }
    }

    fn sample_section(title: &str) -> Section {
        Section {
            id: Some(Uuid::new_v4()),
            css_classes: vec![],
            sub_sections: vec![],
            content: vec![],
            visible_in_toc: true,
            metadata: SectionMetadata {
                title: title.to_string(),
                toc_title_subtitle_override: None,
                subtitle: None,
                authors: vec![],
                editors: vec![],
                web_url: None,
                identifiers: vec![],
                published: None,
                last_changed: None,
                lang: None,
                custom_fields: HashMap::new(),
            },
        }
    }

    async fn seed_project(pool: &PgPool) -> Uuid {
        let team_id = users::ensure_default_team(pool).await.unwrap();
        sqlx::query_scalar!(
            "INSERT INTO projects (title, owner_team_id) VALUES ('Test', $1) RETURNING id",
            team_id
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[sqlx::test]
    async fn tree_reconstruction_orders_by_position(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;

        let root1 = sample_section("Root 1");
        insert_at_end(&pool, &dummy_settings(), project_id, None, &root1)
            .await
            .unwrap();
        let root2 = sample_section("Root 2");
        insert_at_end(&pool, &dummy_settings(), project_id, None, &root2)
            .await
            .unwrap();
        let child = sample_section("Child of Root 1");
        insert_at_end(&pool, &dummy_settings(), project_id, root1.id, &child)
            .await
            .unwrap();

        let tree = get_tree_for_project(&pool, project_id).await.unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].metadata.title, "Root 1");
        assert_eq!(tree[1].metadata.title, "Root 2");
        assert_eq!(tree[0].sub_sections.len(), 1);
        assert_eq!(tree[0].sub_sections[0].metadata.title, "Child of Root 1");
        Ok(())
    }

    #[sqlx::test]
    async fn person_link_requires_exactly_one_of_id_or_name(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let section_id = sqlx::query_scalar!(
            "INSERT INTO sections (project_id, position, title) VALUES ($1, 1000, 'S') RETURNING id",
            project_id
        )
        .fetch_one(&pool)
        .await?;

        let result = sqlx::query!(
            "INSERT INTO persons_sections (section_id, role, position) VALUES ($1, 'author', 0)",
            section_id
        )
        .execute(&pool)
        .await;
        assert!(result.is_err());
        Ok(())
    }

    /// `insert_at_end` must persist non-empty `content` to the filesystem — otherwise CRDT
    /// bytes produced by e.g. import are silently dropped (the section row exists, but its
    /// body never lands on disk, so it opens blank).
    #[sqlx::test]
    async fn insert_at_end_persists_content_to_filesystem(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let settings = dummy_settings();

        let mut section = sample_section("With content");
        section.content = vec![1, 2, 3, 4];
        let id = section.id.unwrap();

        insert_at_end(&pool, &settings, project_id, None, &section)
            .await
            .unwrap();

        let on_disk = crate::db::section_content::read(&settings, id)
            .await
            .unwrap();
        assert_eq!(on_disk, vec![1, 2, 3, 4]);

        crate::db::section_content::delete(&settings, id)
            .await
            .unwrap();
        Ok(())
    }

    /// `insert_at_end` must recursively insert `sub_sections` too — otherwise a caller-supplied
    /// nested tree is silently truncated to just its top-level section.
    #[sqlx::test]
    async fn insert_at_end_persists_nested_sub_sections(pool: PgPool) -> sqlx::Result<()> {
        let project_id = seed_project(&pool).await;
        let settings = dummy_settings();

        let mut root = sample_section("Root");
        let mut child = sample_section("Child");
        let grandchild = sample_section("Grandchild");
        child.sub_sections = vec![grandchild.clone()];
        root.sub_sections = vec![child.clone()];

        insert_at_end(&pool, &settings, project_id, None, &root)
            .await
            .unwrap();

        let tree = get_tree_for_project(&pool, project_id).await.unwrap();
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].sub_sections.len(), 1);
        assert_eq!(tree[0].sub_sections[0].metadata.title, "Child");
        assert_eq!(tree[0].sub_sections[0].sub_sections.len(), 1);
        assert_eq!(
            tree[0].sub_sections[0].sub_sections[0].metadata.title,
            "Grandchild"
        );
        Ok(())
    }
}
