//! `persons` / `biographies`.
//!
//! [`vb_exchange::projects::Person`]/[`Biography`] are defined in an external crate
//! (`vb-exchange`), which implements `sqlx::FromRow` for both directly (gated behind its
//! `sqlx` feature) — so reads here use `sqlx::query_as` straight into the domain structs,
//! no named intermediate row type. `Person::bios` isn't a plain column (biographies live in
//! their own table), so `FromRow` always leaves it `None`; callers that need it fetch
//! separately via [`fetch_bios`] and fill the field in afterward. Because `query_as` (not the
//! compile-time-checked `query_as!` macro) is what consumes a `FromRow` impl, these read
//! queries are runtime-checked rather than macro-checked.
//!
//! Every person is scoped: it either belongs to a team's shared library (`owner_team_id`) or to
//! a single project (`project_id`), exactly one of the two (`person_scope` check). The scope is
//! part of [`Person`] (`Person::scope`), so every person query selects both columns. Free-text
//! names (`persons_projects.name` / `persons_sections.name`) are not persons and have no scope.

use super::{DbError, project_sections};
use crate::templates_editor::template::{Field, FieldValues, Section, TemplateLayout};
use crate::templates_editor::values;
use sqlx::PgPool;
use sqlx::postgres::PgExecutor;
use sqlx::types::Json;
use std::collections::HashMap;
use std::collections::HashSet;
use uuid::Uuid;
use vb_exchange::projects::{Biography, Person, PersonScope};

/// Loads all biographies for a person from the separate `biographies` table.
async fn fetch_bios<'e>(
    exec: impl PgExecutor<'e>,
    person_id: Uuid,
) -> Result<Vec<Biography>, DbError> {
    let bios: Vec<Biography> =
        sqlx::query_as("SELECT content, language FROM biographies WHERE person_id = $1")
            .bind(person_id)
            .fetch_all(exec)
            .await?;
    Ok(bios)
}

/// Replaces all of a person's biographies with `bios` (delete-then-insert) within an
/// existing transaction/connection.
async fn replace_bios<'e>(
    exec: &mut sqlx::PgConnection,
    person_id: Uuid,
    bios: &[Biography],
) -> Result<(), DbError> {
    sqlx::query!("DELETE FROM biographies WHERE person_id = $1", person_id)
        .execute(&mut *exec)
        .await?;

    for bio in bios {
        let language = bio
            .lang
            .map(|l| l.as_tag().to_string())
            .unwrap_or_else(|| "en-US".to_string());
        sqlx::query!(
            "INSERT INTO biographies (person_id, content, language) VALUES ($1, $2, $3)",
            person_id,
            bio.content,
            language
        )
        .execute(&mut *exec)
        .await?;
    }
    Ok(())
}

/// Columns every [`Person`] query must select (`FromRow` derives `scope` from the last two).
const PERSON_COLUMNS: &str =
    "id, first_names, last_names, orcid, gnd, ror, owner_team_id, project_id";

/// The persons the project bound to `$1` may reference: the condition of [`linkable_ids`].
const PROJECT_SCOPE: &str =
    "(project_id = $1 OR owner_team_id = (SELECT owner_team_id FROM projects WHERE id = $1))";

/// Restricts a person search to one scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeFilter {
    /// A team's shared library only.
    Team(Uuid),
    /// The project's own persons plus the library of the team owning the project.
    Project(Uuid),
}

/// A place a person is linked from: a project's authors/editors, or one of its sections'.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PersonUsage {
    pub project_id: Uuid,
    pub project_title: String,
    pub section_id: Option<Uuid>,
    pub section_title: Option<String>,
    pub role: String,
}

/// Fetches a person by id, including their biographies.
pub async fn get(pool: &PgPool, id: Uuid) -> Result<Person, DbError> {
    let mut person: Person = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PERSON_COLUMNS} FROM persons WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or(DbError::NotFound("person"))?;

    person.bios = Some(fetch_bios(pool, id).await?);
    Ok(person)
}

/// The persons with the given ids that `project_id` may reference (see [`linkable_ids`]), with
/// their biographies. Other ids are left out, e.g. links to persons of another team stored before
/// the scope checks existed.
pub async fn get_many(
    pool: &PgPool,
    project_id: Uuid,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Person>, DbError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let persons: Vec<Person> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PERSON_COLUMNS} FROM persons WHERE {PROJECT_SCOPE} AND id = ANY($2)"
    )))
    .bind(project_id)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let ids: Vec<Uuid> = persons.iter().filter_map(|person| person.id).collect();

    #[derive(sqlx::FromRow)]
    struct PersonBio {
        person_id: Uuid,
        #[sqlx(flatten)]
        bio: Biography,
    }
    let bios: Vec<PersonBio> = sqlx::query_as(
        "SELECT person_id, content, language FROM biographies WHERE person_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut persons: HashMap<Uuid, Person> = persons
        .into_iter()
        .filter_map(|mut person| {
            person.bios = Some(vec![]);
            Some((person.id?, person))
        })
        .collect();
    for PersonBio { person_id, bio } in bios {
        if let Some(bios) = persons.get_mut(&person_id).and_then(|p| p.bios.as_mut()) {
            bios.push(bio);
        }
    }
    Ok(persons)
}

/// Checks whether a person with the given id exists.
pub async fn exists<'e>(exec: impl PgExecutor<'e>, id: Uuid) -> Result<bool, DbError> {
    let exists = sqlx::query_scalar!("SELECT EXISTS(SELECT 1 FROM persons WHERE id = $1)", id)
        .fetch_one(exec)
        .await?;
    Ok(exists.unwrap_or(false))
}

/// Inserts `person` (which must already have `id` assigned by the caller, matching today's
/// API-level id-assignment convention, and a `scope`) plus its biographies, in one transaction.
pub async fn insert(pool: &PgPool, person: &Person) -> Result<(), DbError> {
    let id = person
        .id
        .ok_or(DbError::Conflict("person id must be assigned".to_string()))?;
    let (owner_team_id, project_id) = match person.scope {
        Some(PersonScope::Team(team_id)) => (Some(team_id), None),
        Some(PersonScope::Project(project_id)) => (None, Some(project_id)),
        None => return Err(DbError::Conflict("person scope must be set".to_string())),
    };
    let mut tx = pool.begin().await?;

    sqlx::query!(
        "INSERT INTO persons (id, first_names, last_names, orcid, gnd, ror, owner_team_id, project_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        id,
        person.first_names,
        person.last_names,
        person.orcid.as_ref().map(|i| &i.value),
        person.gnd.as_ref().map(|i| &i.value),
        person.ror.as_ref().map(|i| &i.value),
        owner_team_id,
        project_id,
    )
    .execute(&mut *tx)
    .await?;

    replace_bios(&mut tx, id, person.bios.as_deref().unwrap_or(&[])).await?;

    tx.commit().await?;
    Ok(())
}

/// Updates `person`'s core fields and replaces its biographies, in one transaction.
/// Fails with [`DbError::NotFound`] if no row with that id exists.
///
/// `person.scope` is deliberately ignored: a person's scope only ever changes through
/// [`promote_to_team`].
pub async fn update(pool: &PgPool, person: &Person) -> Result<(), DbError> {
    let id = person
        .id
        .ok_or(DbError::Conflict("person id must be assigned".to_string()))?;
    let mut tx = pool.begin().await?;

    let result = sqlx::query!(
        "UPDATE persons SET first_names = $2, last_names = $3, orcid = $4, gnd = $5, ror = $6 WHERE id = $1",
        id,
        person.first_names,
        person.last_names,
        person.orcid.as_ref().map(|i| &i.value),
        person.gnd.as_ref().map(|i| &i.value),
        person.ror.as_ref().map(|i| &i.value),
    )
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound("person"));
    }

    replace_bios(&mut tx, id, person.bios.as_deref().unwrap_or(&[])).await?;

    tx.commit().await?;
    Ok(())
}

/// Deletes a person by id. Fails with [`DbError::NotFound`] if no row with that id exists.
///
/// Links from projects/sections are removed by the foreign-key cascade. Callers that want to
/// keep credits as free text first run [`convert_links_to_names`] in the same transaction.
pub async fn delete<'e>(exec: impl PgExecutor<'e>, id: Uuid) -> Result<(), DbError> {
    let result = sqlx::query!("DELETE FROM persons WHERE id = $1", id)
        .execute(exec)
        .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound("person"));
    }
    Ok(())
}

/// Returns the scope of a person. Fails with [`DbError::NotFound`] if it doesn't exist.
pub async fn scope_of<'e>(exec: impl PgExecutor<'e>, id: Uuid) -> Result<PersonScope, DbError> {
    let row = sqlx::query!(
        "SELECT owner_team_id, project_id FROM persons WHERE id = $1",
        id
    )
    .fetch_optional(exec)
    .await?
    .ok_or(DbError::NotFound("person"))?;
    match (row.owner_team_id, row.project_id) {
        (Some(team_id), _) => Ok(PersonScope::Team(team_id)),
        (None, Some(project_id)) => Ok(PersonScope::Project(project_id)),
        (None, None) => Err(DbError::Conflict("person has no scope".to_string())),
    }
}

/// Case-insensitive substring search across name/orcid/gnd/ror within `filter`. Biographies
/// are not fetched for search results (not needed by the person-picker UI these results feed).
pub async fn search(
    pool: &PgPool,
    query: &str,
    limit: i64,
    filter: ScopeFilter,
) -> Result<Vec<Person>, DbError> {
    let pattern = format!("%{}%", query);
    let (scope_condition, scope_id) = match filter {
        ScopeFilter::Team(team_id) => ("owner_team_id = $1", team_id),
        ScopeFilter::Project(project_id) => (PROJECT_SCOPE, project_id),
    };
    // Safe: `scope_condition` is one of the fixed strings above, never caller-supplied data.
    let sql = format!(
        "SELECT {PERSON_COLUMNS} FROM persons
         WHERE {scope_condition}
           AND (first_names ILIKE $2 OR last_names ILIKE $2
                OR orcid ILIKE $2 OR gnd ILIKE $2 OR ror ILIKE $2)
         ORDER BY last_names LIMIT $3"
    );
    let people: Vec<Person> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(scope_id)
        .bind(pattern)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(people)
}

/// Returns every person private to `project_id`, ordered by last name.
pub async fn list_for_project(pool: &PgPool, project_id: Uuid) -> Result<Vec<Person>, DbError> {
    let people: Vec<Person> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PERSON_COLUMNS} FROM persons WHERE project_id = $1 ORDER BY last_names"
    )))
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(people)
}

/// Sort order for [`list_for_team_paginated`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PersonOrderBy {
    FirstnameAscending,
    FirstnameDescending,
    LastnameAscending,
    LastnameDescending,
}

impl PersonOrderBy {
    /// Fixed SQL fragment for this variant (not user input, so safe to splice into the query).
    fn as_sql(self) -> &'static str {
        match self {
            PersonOrderBy::FirstnameAscending => "first_names ASC",
            PersonOrderBy::FirstnameDescending => "first_names DESC",
            PersonOrderBy::LastnameAscending => "last_names ASC",
            PersonOrderBy::LastnameDescending => "last_names DESC",
        }
    }
}

/// Returns one page of a team's person library, sorted and limited by the database
/// (`ORDER BY` / `LIMIT` / `OFFSET`) rather than in application code.
pub async fn list_for_team_paginated(
    pool: &PgPool,
    team_id: Uuid,
    order_by: PersonOrderBy,
    offset: i64,
    limit: i64,
) -> Result<Vec<Person>, DbError> {
    let query = format!(
        "SELECT {PERSON_COLUMNS} FROM persons WHERE owner_team_id = $1 ORDER BY {} LIMIT $2 OFFSET $3",
        order_by.as_sql()
    );
    // Safe: `order_by.as_sql()` only ever yields one of the fixed strings in `PersonOrderBy::as_sql`,
    // never caller-supplied data.
    let people: Vec<Person> = sqlx::query_as(sqlx::AssertSqlSafe(query))
        .bind(team_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(people)
}

/// Number of persons in a team's library.
pub async fn count_for_team(pool: &PgPool, team_id: Uuid) -> Result<i64, DbError> {
    let count = sqlx::query_scalar!(
        "SELECT COUNT(*) FROM persons WHERE owner_team_id = $1",
        team_id
    )
    .fetch_one(pool)
    .await?;
    Ok(count.unwrap_or(0))
}

/// Of `person_ids`, returns those that may be linked as author/editor of `project_id`: they
/// are private to that very project, or part of the library of the team owning the project.
/// Unknown ids are simply absent from the result.
pub async fn linkable_ids<'e>(
    exec: impl PgExecutor<'e>,
    person_ids: &[Uuid],
    project_id: Uuid,
) -> Result<HashSet<Uuid>, DbError> {
    let ids = sqlx::query_scalar!(
        r#"SELECT p.id FROM persons p
           JOIN projects pr ON pr.id = $2
           WHERE p.id = ANY($1)
             AND (p.project_id = pr.id OR p.owner_team_id = pr.owner_team_id)"#,
        person_ids,
        project_id
    )
    .fetch_all(exec)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Moves a project-private person into the library of the team owning that project. The id
/// stays the same, so existing links remain valid. Fails with [`DbError::NotFound`] for an
/// unknown person and [`DbError::Conflict`] if the person is already a team person.
pub async fn promote_to_team(pool: &PgPool, id: Uuid) -> Result<(), DbError> {
    let result = sqlx::query!(
        "UPDATE persons SET owner_team_id = pr.owner_team_id, project_id = NULL
         FROM projects pr
         WHERE persons.id = $1 AND persons.project_id = pr.id",
        id
    )
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        return if exists(pool, id).await? {
            Err(DbError::Conflict(
                "person already belongs to the team library".to_string(),
            ))
        } else {
            Err(DbError::NotFound("person"))
        };
    }
    Ok(())
}

/// Lists every project (and, for sections below the root sections, section) that links to the
/// person. `role` is the path of the field holding the link (e.g. `authors`).
pub async fn usage(pool: &PgPool, id: Uuid) -> Result<Vec<PersonUsage>, DbError> {
    /// project id and title, section id, parent id, view and values, field path
    type UsageRow = (
        Uuid,
        String,
        Uuid,
        Option<Uuid>,
        String,
        Json<FieldValues>,
        String,
    );
    let rows: Vec<UsageRow> = sqlx::query_as(
        "SELECT pr.id, pr.title, s.id, s.parent_id, s.view, s.field_values, l.field_path
             FROM project_section_persons l
             JOIN project_sections s ON s.id = l.section_id
             JOIN projects pr ON pr.id = s.project_id
             WHERE l.person_id = $1
             ORDER BY pr.title, s.created_at, l.field_path",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;

    let mut layouts: HashMap<Uuid, TemplateLayout> = HashMap::new();
    let mut usages = Vec::with_capacity(rows.len());
    for (project_id, project_title, section_id, parent_id, view, Json(values), field_path) in rows {
        if let std::collections::hash_map::Entry::Vacant(entry) = layouts.entry(project_id) {
            entry.insert(project_sections::layout_for(pool, project_id).await?);
        }
        let section = Section {
            id: section_id,
            view,
            values,
            sub_sections: HashMap::new(),
            children: vec![],
        };
        // root sections hold the project's own metadata
        let (section_id, section_title) = match parent_id {
            None => (None, None),
            Some(_) => (
                Some(section_id),
                Some(values::section_title(&layouts[&project_id], &section)),
            ),
        };
        usages.push(PersonUsage {
            project_id,
            project_title,
            section_id,
            section_title,
            role: field_path,
        });
    }
    Ok(usages)
}

/// The names of the persons in `ids` that exist
pub async fn person_names<'e>(
    exec: impl PgExecutor<'e>,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, String>, DbError> {
    let names: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, concat_ws(' ', first_names, last_names) FROM persons WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(exec)
    .await?;
    Ok(names.into_iter().collect())
}

/// A section whose links to a person [`convert_links_to_names`] replaced
#[derive(Debug)]
pub struct ConvertedSection {
    pub project_id: Uuid,
    pub section_id: Uuid,
    /// The rewritten top level values
    pub values: FieldValues,
    /// The fields of the section's view, `None` if the layout has no such view (any more)
    pub fields: Option<Vec<Field>>,
}

/// Replaces every link to the person in the values of sections with a free-text name, so that
/// deleting the person afterwards keeps the credit visible. Free-text names are project-local,
/// which matches where the links lived anyway.
///
/// Returns the (v2) sections whose links were converted. Their projects stay locked (see
/// [`project_sections::lock_project`]) until the end of the transaction.
pub async fn convert_links_to_names(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<Vec<ConvertedSection>, DbError> {
    let name = person_names(&mut *conn, &[id])
        .await?
        .remove(&id)
        .ok_or(DbError::NotFound("person"))?;
    // projects not converted to v2 yet are converted again from their legacy links, see
    // `db::template_v2_migration`. Their links would be deleted with the person.
    sqlx::query(
        "UPDATE persons_projects l SET person_id = NULL, name = $2
         FROM projects p
         WHERE l.person_id = $1 AND p.id = l.project_id AND NOT p.v2_migrated",
    )
    .bind(id)
    .bind(&name)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE persons_sections l SET person_id = NULL, name = $2
         FROM sections s JOIN projects p ON p.id = s.project_id
         WHERE l.person_id = $1 AND s.id = l.section_id AND NOT p.v2_migrated",
    )
    .bind(id)
    .bind(&name)
    .execute(&mut *conn)
    .await?;
    // patches read the sections unlocked under the project lock (see `lock_project`), so the
    // projects are locked first, in a fixed order. A patch can't write the link back afterwards:
    // it either committed before or sees the converted values. The sections are locked as well,
    // for writers that don't take the project lock.
    let projects: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT s.project_id FROM project_section_persons l
         JOIN project_sections s ON s.id = l.section_id
         WHERE l.person_id = $1
         ORDER BY s.project_id",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    for project_id in projects {
        project_sections::lock_project(conn, project_id).await?;
    }
    // The top level fields holding the link come from the side table (`field_path` starts with
    // them).
    let sections: Vec<(Uuid, Uuid, String, Json<FieldValues>, Vec<String>)> = sqlx::query_as(
        "SELECT s.project_id, s.id, s.view, s.field_values,
                ARRAY(SELECT DISTINCT split_part(p.field_path, '.', 1) FROM project_section_persons p
                      WHERE p.section_id = s.id AND p.person_id = $1)
         FROM project_sections s
         WHERE s.id IN (SELECT section_id FROM project_section_persons WHERE person_id = $1)
         FOR UPDATE",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;

    let mut layouts: HashMap<Uuid, TemplateLayout> = HashMap::new();
    let mut converted = Vec::new();
    for (project_id, section_id, view, Json(mut values), fields) in sections {
        let mut changed = FieldValues::default();
        for field in fields {
            if let Some((field, mut value)) = values.0.remove_entry(&field) {
                let mut single = FieldValues(HashMap::from([(field.clone(), value)]));
                values::replace_person(&mut single, id, &name);
                value = single.0.remove(&field).expect("still there");
                changed.0.insert(field, value);
            }
        }
        if changed.0.is_empty() {
            continue;
        }
        let layout = match layouts.entry(project_id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(project_sections::layout_for(&mut *conn, project_id).await?)
            }
        };
        project_sections::write_values(conn, project_id, section_id, &changed, &[], layout).await?;
        converted.push(ConvertedSection {
            project_id,
            section_id,
            values: changed,
            fields: layout.view(&view).map(|view| view.fields.clone()),
        });
    }
    Ok(converted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repositories::users;
    use crate::storage::project_storage::current::PersonUuidOrString;
    use crate::templates_editor::legacy_template::*;
    use crate::templates_editor::template::FieldValue;
    use vb_exchange::projects::{Identifier, IdentifierType};

    fn sample_person(last_names: &str, scope: PersonScope) -> Person {
        Person {
            id: Some(Uuid::new_v4()),
            first_names: Some("First".to_string()),
            last_names: last_names.to_string(),
            orcid: Some(Identifier::new(
                IdentifierType::ORCID,
                "0000-0001".to_string(),
                None,
            )),
            gnd: None,
            ror: None,
            bios: Some(vec![Biography {
                content: "Bio text".to_string(),
                lang: None,
            }]),
            scope: Some(scope),
        }
    }

    async fn new_team(pool: &PgPool, name: &str) -> Uuid {
        sqlx::query_scalar!("INSERT INTO teams (name) VALUES ($1) RETURNING id", name)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn new_project(pool: &PgPool, team_id: Uuid, title: &str) -> Uuid {
        let id = Uuid::new_v4();
        let mut tx = pool.begin().await.unwrap();
        crate::db::repositories::projects::insert(&mut *tx, id, title, None, None, None, team_id)
            .await
            .unwrap();
        project_sections::create_for_project(&mut tx, id, &legacy_layout(), title)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        id
    }

    /// Adds the person to the field `field` of the section, returns the section id
    async fn link(pool: &PgPool, person_id: Uuid, project_id: Uuid, section_id: Uuid, field: &str) {
        let mut tx = pool.begin().await.unwrap();
        project_sections::write_values(
            &mut tx,
            project_id,
            section_id,
            &FieldValues(HashMap::from([(
                field.to_string(),
                FieldValue::Persons(vec![PersonUuidOrString::PersonUuid(person_id)]),
            )])),
            &[],
            &legacy_layout(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn root(pool: &PgPool, project_id: Uuid, view: &str) -> Uuid {
        project_sections::get_tree(pool, project_id)
            .await
            .unwrap()
            .0[view]
            .id
    }

    async fn link_to_project(pool: &PgPool, person_id: Uuid, project_id: Uuid) {
        let metadata = root(pool, project_id, METADATA_VIEW).await;
        link(pool, person_id, project_id, metadata, AUTHORS).await;
    }

    #[sqlx::test]
    async fn insert_and_get_round_trip(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "T").await;
        let person = sample_person("Doe", PersonScope::Team(team_id));
        insert(&pool, &person).await.unwrap();

        let fetched = get(&pool, person.id.unwrap()).await.unwrap();
        assert_eq!(fetched.last_names, "Doe");
        assert_eq!(fetched.scope, Some(PersonScope::Team(team_id)));
        assert_eq!(
            fetched.orcid.as_ref().map(|i| i.value.clone()),
            Some("0000-0001".to_string())
        );
        assert_eq!(fetched.bios.unwrap().len(), 1);
        Ok(())
    }

    #[sqlx::test]
    async fn insert_requires_a_scope(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "T").await;
        let mut person = sample_person("Doe", PersonScope::Team(team_id));
        person.scope = None;
        assert!(matches!(
            insert(&pool, &person).await,
            Err(DbError::Conflict(_))
        ));
        Ok(())
    }

    #[sqlx::test]
    async fn scope_check_rejects_both_or_neither(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "T").await;
        let project_id = new_project(&pool, team_id, "P").await;

        let neither = sqlx::query!("INSERT INTO persons (last_names) VALUES ('Nobody')")
            .execute(&pool)
            .await;
        assert!(neither.is_err());

        let both = sqlx::query!(
            "INSERT INTO persons (last_names, owner_team_id, project_id) VALUES ('Both', $1, $2)",
            team_id,
            project_id
        )
        .execute(&pool)
        .await;
        assert!(both.is_err());
        Ok(())
    }

    #[sqlx::test]
    async fn update_replaces_biographies_without_duplicates(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "T").await;
        let mut person = sample_person("Smith", PersonScope::Team(team_id));
        insert(&pool, &person).await.unwrap();

        person.bios = Some(vec![Biography {
            content: "Updated bio".to_string(),
            lang: None,
        }]);
        update(&pool, &person).await.unwrap();

        let fetched = get(&pool, person.id.unwrap()).await.unwrap();
        let bios = fetched.bios.unwrap();
        assert_eq!(bios.len(), 1);
        assert_eq!(bios[0].content, "Updated bio");
        Ok(())
    }

    #[sqlx::test]
    async fn update_ignores_scope_in_body(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "T").await;
        let other_team = new_team(&pool, "Other").await;
        let mut person = sample_person("Smith", PersonScope::Team(team_id));
        insert(&pool, &person).await.unwrap();

        person.scope = Some(PersonScope::Team(other_team));
        update(&pool, &person).await.unwrap();

        assert_eq!(
            scope_of(&pool, person.id.unwrap()).await.unwrap(),
            PersonScope::Team(team_id)
        );
        Ok(())
    }

    #[sqlx::test]
    async fn linked_persons_are_only_deleted_after_converting_the_links(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        let team_id = users::ensure_default_team(&pool).await.unwrap();
        let person = sample_person("Jones", PersonScope::Team(team_id));
        insert(&pool, &person).await.unwrap();
        let person_id = person.id.unwrap();

        let project_id = new_project(&pool, team_id, "Test").await;
        link_to_project(&pool, person_id, project_id).await;

        assert!(matches!(
            delete(&pool, person_id).await,
            Err(DbError::Conflict(_))
        ));
        let mut tx = pool.begin().await?;
        convert_links_to_names(&mut tx, person_id).await.unwrap();
        delete(&mut *tx, person_id).await.unwrap();
        tx.commit().await?;
        assert!(usage(&pool, person_id).await.unwrap().is_empty());
        Ok(())
    }

    #[sqlx::test]
    async fn search_matches_each_indexed_column(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "T").await;
        let filter = ScopeFilter::Team(team_id);
        insert(
            &pool,
            &sample_person("Zimmermann", PersonScope::Team(team_id)),
        )
        .await
        .unwrap();
        let by_last_name = search(&pool, "Zimmer", 10, filter).await.unwrap();
        assert_eq!(by_last_name.len(), 1);

        let by_orcid = search(&pool, "0000-0001", 10, filter).await.unwrap();
        assert_eq!(by_orcid.len(), 1);

        let no_match = search(&pool, "nonexistent", 10, filter).await.unwrap();
        assert!(no_match.is_empty());
        Ok(())
    }

    #[sqlx::test]
    async fn search_and_list_are_isolated_per_scope(pool: PgPool) -> sqlx::Result<()> {
        let team_a = new_team(&pool, "A").await;
        let team_b = new_team(&pool, "B").await;
        let project_a1 = new_project(&pool, team_a, "A1").await;
        let project_a2 = new_project(&pool, team_a, "A2").await;
        let project_b = new_project(&pool, team_b, "B1").await;

        insert(&pool, &sample_person("TeamA", PersonScope::Team(team_a)))
            .await
            .unwrap();
        insert(&pool, &sample_person("TeamB", PersonScope::Team(team_b)))
            .await
            .unwrap();
        insert(
            &pool,
            &sample_person("OnlyA1", PersonScope::Project(project_a1)),
        )
        .await
        .unwrap();
        insert(
            &pool,
            &sample_person("OnlyB", PersonScope::Project(project_b)),
        )
        .await
        .unwrap();

        let names = |people: Vec<Person>| -> Vec<String> {
            people.into_iter().map(|p| p.last_names).collect()
        };

        // team library: library persons only, never project persons or other teams
        assert_eq!(
            names(
                search(&pool, "", 10, ScopeFilter::Team(team_a))
                    .await
                    .unwrap()
            ),
            ["TeamA"]
        );
        // project view: its own persons + its team's library
        assert_eq!(
            names(
                search(&pool, "", 10, ScopeFilter::Project(project_a1))
                    .await
                    .unwrap()
            ),
            ["OnlyA1", "TeamA"]
        );
        // a sibling project in the same team doesn't see A1's private person
        assert_eq!(
            names(
                search(&pool, "", 10, ScopeFilter::Project(project_a2))
                    .await
                    .unwrap()
            ),
            ["TeamA"]
        );

        assert_eq!(count_for_team(&pool, team_a).await.unwrap(), 1);
        let page = list_for_team_paginated(&pool, team_b, PersonOrderBy::LastnameAscending, 0, 10)
            .await
            .unwrap();
        assert_eq!(names(page), ["TeamB"]);
        assert_eq!(
            names(list_for_project(&pool, project_a1).await.unwrap()),
            ["OnlyA1"]
        );
        Ok(())
    }

    #[sqlx::test]
    async fn linkable_ids_follow_scope(pool: PgPool) -> sqlx::Result<()> {
        let team_a = new_team(&pool, "A").await;
        let team_b = new_team(&pool, "B").await;
        let project_a1 = new_project(&pool, team_a, "A1").await;
        let project_a2 = new_project(&pool, team_a, "A2").await;
        let project_b = new_project(&pool, team_b, "B1").await;

        let library = sample_person("Library", PersonScope::Team(team_a));
        let private = sample_person("Private", PersonScope::Project(project_a1));
        insert(&pool, &library).await.unwrap();
        insert(&pool, &private).await.unwrap();
        let (library, private) = (library.id.unwrap(), private.id.unwrap());

        let unknown = Uuid::new_v4();
        let all = [library, private, unknown];
        let linkable = |project| {
            let pool = pool.clone();
            async move { linkable_ids(&pool, &all, project).await.unwrap() }
        };
        assert_eq!(
            linkable(project_a1).await,
            HashSet::from([library, private])
        );
        assert_eq!(linkable(project_a2).await, HashSet::from([library]));
        assert!(linkable(project_b).await.is_empty());
        assert!(
            linkable_ids(&pool, &[], project_a1)
                .await
                .unwrap()
                .is_empty()
        );
        Ok(())
    }

    #[sqlx::test]
    async fn promote_moves_person_to_team_and_keeps_links(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "A").await;
        let project_id = new_project(&pool, team_id, "A1").await;
        let person = sample_person("Private", PersonScope::Project(project_id));
        insert(&pool, &person).await.unwrap();
        let id = person.id.unwrap();
        link_to_project(&pool, id, project_id).await;

        promote_to_team(&pool, id).await.unwrap();
        assert_eq!(
            scope_of(&pool, id).await.unwrap(),
            PersonScope::Team(team_id)
        );
        assert_eq!(usage(&pool, id).await.unwrap().len(), 1);

        assert!(matches!(
            promote_to_team(&pool, id).await,
            Err(DbError::Conflict(_))
        ));
        assert!(matches!(
            promote_to_team(&pool, Uuid::new_v4()).await,
            Err(DbError::NotFound("person"))
        ));
        Ok(())
    }

    #[sqlx::test]
    async fn usage_lists_project_and_section_links(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "A").await;
        let project_id = new_project(&pool, team_id, "My book").await;
        let person = sample_person("Author", PersonScope::Team(team_id));
        insert(&pool, &person).await.unwrap();
        let id = person.id.unwrap();
        assert!(usage(&pool, id).await.unwrap().is_empty());

        link_to_project(&pool, id, project_id).await;
        let layout = legacy_layout();
        let mut chapter = values::instantiate(&layout, SECTION_VIEW).unwrap();
        chapter
            .values
            .0
            .insert(TITLE.to_string(), FieldValue::Text("Chapter 1".to_string()));
        let section_id = chapter.id;
        let contents = root(&pool, project_id, CONTENTS_VIEW).await;
        let mut tx = pool.begin().await?;
        project_sections::add_child(&mut tx, project_id, contents, None, &chapter)
            .await
            .unwrap();
        tx.commit().await?;
        link(&pool, id, project_id, section_id, EDITORS).await;

        let usages = usage(&pool, id).await.unwrap();
        assert_eq!(usages.len(), 2);
        assert!(
            usages
                .iter()
                .all(|u| u.project_id == project_id && u.project_title == "My book")
        );
        assert!(
            usages
                .iter()
                .any(|u| u.section_id.is_none() && u.role == "authors")
        );
        assert!(usages.iter().any(|u| u.section_id == Some(section_id)
            && u.section_title.as_deref() == Some("Chapter 1")
            && u.role == "editors"));
        Ok(())
    }

    #[sqlx::test]
    async fn convert_links_to_names_keeps_credit_after_delete(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "A").await;
        let project_id = new_project(&pool, team_id, "My book").await;
        let person = sample_person("Author", PersonScope::Team(team_id));
        insert(&pool, &person).await.unwrap();
        let id = person.id.unwrap();
        link_to_project(&pool, id, project_id).await;

        let mut tx = pool.begin().await?;
        let converted = convert_links_to_names(&mut tx, id).await.unwrap();
        let [section] = &converted[..] else {
            panic!("one section is converted: {converted:?}");
        };
        assert_eq!(section.project_id, project_id);
        assert_eq!(
            section.values.0.keys().collect::<Vec<_>>(),
            vec![AUTHORS],
            "only the rewritten field"
        );
        delete(&mut *tx, id).await.unwrap();
        tx.commit().await?;

        let metadata = project_sections::get(
            &pool,
            project_id,
            root(&pool, project_id, METADATA_VIEW).await,
        )
        .await
        .unwrap();
        assert_eq!(
            metadata.values.0[AUTHORS],
            FieldValue::Persons(vec![PersonUuidOrString::NameString(
                "First Author".to_string()
            )])
        );
        assert!(!exists(&pool, id).await.unwrap());
        Ok(())
    }

    #[sqlx::test]
    async fn convert_links_to_names_keeps_legacy_credit(pool: PgPool) -> sqlx::Result<()> {
        let team_id = new_team(&pool, "A").await;
        let project_id = new_project(&pool, team_id, "My book").await;
        // a project whose conversion to v2 failed and is retried from the legacy links
        sqlx::query("UPDATE projects SET v2_migrated = false WHERE id = $1")
            .bind(project_id)
            .execute(&pool)
            .await?;
        let person = sample_person("Author", PersonScope::Team(team_id));
        insert(&pool, &person).await.unwrap();
        let id = person.id.unwrap();
        sqlx::query(
            "INSERT INTO persons_projects (person_id, project_id, role, position)
             VALUES ($1, $2, 'author', 0)",
        )
        .bind(id)
        .bind(project_id)
        .execute(&pool)
        .await?;

        let mut tx = pool.begin().await?;
        convert_links_to_names(&mut tx, id).await.unwrap();
        delete(&mut *tx, id).await.unwrap();
        tx.commit().await?;

        let legacy: Vec<(Option<Uuid>, Option<String>)> =
            sqlx::query_as("SELECT person_id, name FROM persons_projects WHERE project_id = $1")
                .bind(project_id)
                .fetch_all(&pool)
                .await?;
        assert_eq!(legacy, vec![(None, Some("First Author".to_string()))]);
        Ok(())
    }

    #[sqlx::test]
    async fn get_many_leaves_out_persons_of_other_teams(pool: PgPool) -> sqlx::Result<()> {
        let team = new_team(&pool, "Ours").await;
        let other_team = new_team(&pool, "Theirs").await;
        let project = new_project(&pool, team, "Book").await;
        let ours = sample_person("Ours", PersonScope::Team(team));
        let private = sample_person("Private", PersonScope::Project(project));
        let theirs = sample_person("Theirs", PersonScope::Team(other_team));
        for person in [&ours, &private, &theirs] {
            insert(&pool, person).await.unwrap();
        }

        let ids = [ours.id.unwrap(), private.id.unwrap(), theirs.id.unwrap()];
        let persons = get_many(&pool, project, &ids).await.unwrap();
        let mut found: Vec<&str> = persons.values().map(|p| p.last_names.as_str()).collect();
        found.sort();
        assert_eq!(found, vec!["Ours", "Private"]);
        assert_eq!(persons[&ours.id.unwrap()].bios.as_ref().unwrap().len(), 1);
        Ok(())
    }
}
