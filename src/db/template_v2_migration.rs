//! Migration of the old templates and project data to the v2 template types
//! ([`TemplateLayout`](crate::templates_editor::template::TemplateLayout) /
//! [`ProjectViews`]).
//!
//! Every old template gets the [`legacy_layout`], which reproduces the fixed project metadata,
//! settings and section tree all templates had before v2. Every project's old data (`projects`
//! columns, `persons_projects`, `sections`, `persons_sections`) is converted into
//! [`ProjectViews`] of that layout. Section contents stay where they are: a section keeps its id,
//! and its `content` field references the existing CRDT file (see `db::section_content`).
//!
//! Runs at startup (see `main.rs`) and is idempotent. Until the editors write v2 data
//! themselves, the old columns are the source of truth, so the views of every project are
//! rebuilt on each run.

use crate::db::repositories::{DbError, projects, sections, templates};
use crate::settings::Settings;
use crate::storage::project_storage::current::{PersonUuidOrString, ProjectMetadataV5};
use crate::storage::project_storage::sections::Section as OldSection;
use crate::templates_editor::git;
use crate::templates_editor::legacy_template::*;
use crate::templates_editor::template::{
    ChoiceValue, FieldValue, FieldValues, ProjectViews, Section, TemplateData, UploadedFile,
};
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;
use vb_exchange::projects::{Identifier, IdentifierType, Keyword, License, ProjectSettingsV5};

/// Gives every template without a layout the legacy layout, and (re)builds the views of every
/// project from its old data.
pub async fn migrate_to_v2(pool: &PgPool, settings: &Settings) -> Result<(), DbError> {
    let template = TemplateData {
        name: String::new(),
        description: String::new(),
        export_formats: HashMap::new(),
        layout: legacy_layout(),
    };
    if let Err(errors) = template.validate() {
        let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
        panic!(
            "The legacy template layout is invalid: {}",
            errors.join(", ")
        );
    }

    let migrated_templates = templates::set_missing_layouts(pool).await?;
    if !migrated_templates.is_empty() {
        info!(
            "Migrated {} templates to the v2 template layout.",
            migrated_templates.len()
        );
    }
    for template_id in migrated_templates {
        git::commit(
            pool,
            settings,
            template_id,
            git::lock(template_id).await,
            "Migrate to v2 template layout",
        )
        .await;
    }

    // TODO(v2 cutover): only fill projects without views once the editors write views
    let mut updated = 0;
    for project_id in projects::list_ids(pool).await? {
        match sync_project(pool, project_id).await {
            Ok(true) => updated += 1,
            Ok(false) => {}
            Err(e) => error!("Couldn't migrate project {project_id} to v2: {e:?}"),
        }
    }
    if updated > 0 {
        info!("Updated the v2 views of {updated} projects.");
    }
    Ok(())
}

/// Rebuilds the views of one project, returns whether they changed.
async fn sync_project(pool: &PgPool, project_id: Uuid) -> Result<bool, DbError> {
    let views = build_project_views(pool, project_id).await?;
    let mut tx = pool.begin().await?;
    // lock the row, so a concurrent migration (another instance) can't interleave
    sqlx::query("SELECT 1 FROM projects WHERE id = $1 FOR UPDATE")
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
    if projects::get_views(&mut *tx, project_id).await?.as_ref() == Some(&views) {
        return Ok(false);
    }
    projects::set_views(&mut *tx, project_id, &views).await?;
    tx.commit().await?;
    Ok(true)
}

/// Reads the old data of a project and converts it, see [`project_views`].
async fn build_project_views(pool: &PgPool, project_id: Uuid) -> Result<ProjectViews, DbError> {
    let mut tx = pool.begin().await?;
    let metadata = projects::get_metadata_in_tx(&mut tx, project_id).await?;
    let project_settings = projects::get_settings_in_tx(&mut tx, project_id).await?;
    tx.commit().await?;
    let sections = sections::get_tree_for_project(pool, project_id).await?;
    Ok(project_views(
        project_id,
        &metadata,
        &project_settings,
        &sections,
    ))
}

/// Converts the old data of a project to [`ProjectViews`] of the [`legacy_layout`]. Root
/// sections get ids derived from the project id, so converting the same data twice gives the
/// same result.
pub fn project_views(
    project_id: Uuid,
    metadata: &ProjectMetadataV5,
    project_settings: &ProjectSettingsV5,
    sections: &[OldSection],
) -> ProjectViews {
    let root = |view: &str, values: FieldValues, children: Vec<Section>| Section {
        id: Uuid::new_v5(&project_id, view.as_bytes()),
        view: view.to_string(),
        values,
        sub_sections: HashMap::new(),
        children,
    };
    let mut custom_fields = metadata.custom_fields.clone();
    let settings_values = settings_values(project_id, project_settings, &mut custom_fields);
    let metadata_values = metadata_values(metadata, custom_fields);

    ProjectViews(HashMap::from([
        (
            METADATA_VIEW.to_string(),
            root(METADATA_VIEW, metadata_values, vec![]),
        ),
        (
            SETTINGS_VIEW.to_string(),
            root(SETTINGS_VIEW, settings_values, vec![]),
        ),
        (
            CONTENTS_VIEW.to_string(),
            root(
                CONTENTS_VIEW,
                FieldValues::default(),
                sections.iter().filter_map(section).collect(),
            ),
        ),
    ]))
}

/// Collects field values, leaving out empty ones (fields without a value are missing).
#[derive(Default)]
struct Values(HashMap<String, FieldValue>);

impl Values {
    fn set(&mut self, name: &str, value: FieldValue) {
        self.0.insert(name.to_string(), value);
    }

    fn text(&mut self, name: &str, value: Option<&str>) {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            self.set(name, FieldValue::Text(value.to_string()));
        }
    }

    fn list(&mut self, name: &str, rows: Vec<FieldValues>) {
        if !rows.is_empty() {
            self.set(name, FieldValue::List(rows));
        }
    }

    fn persons(&mut self, name: &str, persons: &[PersonUuidOrString]) {
        if !persons.is_empty() {
            self.set(name, FieldValue::Persons(persons.to_vec()));
        }
    }

    fn keywords(&mut self, name: &str, keywords: Vec<Keyword>) {
        if !keywords.is_empty() {
            self.set(name, FieldValue::GndTags(keywords));
        }
    }

    fn date(&mut self, name: &str, date: Option<chrono::NaiveDate>) {
        if let Some(date) = date {
            self.set(name, FieldValue::Date(date));
        }
    }

    fn into_field_values(self) -> FieldValues {
        FieldValues(self.0)
    }
}

fn metadata_values(
    metadata: &ProjectMetadataV5,
    custom_fields: HashMap<String, JsonValue>,
) -> FieldValues {
    let mut values = Values::default();
    values.text(TITLE, Some(&metadata.title));
    values.text(SUBTITLE, metadata.subtitle.as_deref());
    values.persons(AUTHORS, metadata.authors.as_deref().unwrap_or_default());
    values.persons(EDITORS, metadata.editors.as_deref().unwrap_or_default());
    values.text(WEB_URL, metadata.web_url.as_deref());
    values.list(
        IDENTIFIERS,
        identifier_rows(metadata.identifiers.as_deref().unwrap_or_default()),
    );
    values.date(PUBLISHED, metadata.published);
    if let Some(languages) = metadata.languages.as_ref().filter(|l| !l.is_empty()) {
        values.set(LANGUAGES, FieldValue::Languages(languages.clone()));
    }
    if let Some(pages) = metadata.number_of_pages {
        values.set(NUMBER_OF_PAGES, FieldValue::Int(pages.into()));
    }
    values.text(SHORT_ABSTRACT, metadata.short_abstract.as_deref());
    values.text(LONG_ABSTRACT, metadata.long_abstract.as_deref());
    values.keywords(KEYWORDS, metadata.keywords.clone().unwrap_or_default());
    if let Some(ddc) = metadata.ddc.as_ref().filter(|ddc| !ddc.is_empty()) {
        values.set(DDC, FieldValue::Ddc(ddc.clone()));
    }
    if let Some(license) = &metadata.license {
        values.set(LICENSE, FieldValue::Choice(license_choice(license)));
    }
    values.text(SERIES, metadata.series.as_deref());
    values.text(VOLUME, metadata.volume.as_deref());
    values.text(EDITION, metadata.edition.as_deref());
    values.text(PUBLISHER, metadata.publisher.as_deref());
    values.list(CUSTOM_FIELDS, custom_field_rows(custom_fields));
    values.into_field_values()
}

/// Values that don't fit their v2 field are put into `custom_fields` (of the metadata, as the
/// settings view has none) under the name of their old column, so nothing is lost.
fn settings_values(
    project_id: Uuid,
    project_settings: &ProjectSettingsV5,
    custom_fields: &mut HashMap<String, JsonValue>,
) -> FieldValues {
    let mut values = Values::default();
    values.set(TOC_ENABLED, FieldValue::Bool(project_settings.toc_enabled));
    if let Some(style) = project_settings
        .csl_style
        .as_ref()
        .filter(|s| !s.is_empty())
    {
        values.set(CSL_STYLE, FieldValue::CslStyle(style.clone()));
    }
    if let Some(code) = project_settings
        .csl_language_code
        .as_ref()
        .filter(|code| !code.is_empty())
    {
        match language::Language::from_tag(code) {
            Some(language) => values.set(CSL_LANGUAGE, FieldValue::Languages(vec![language])),
            None => insert_unique(custom_fields, "csl_language_code", code),
        }
    }
    for (name, column, path) in [
        (
            COVER_IMAGE,
            "cover_image_path",
            &project_settings.cover_image_path,
        ),
        (
            BACKCOVER_IMAGE,
            "backcover_image_path",
            &project_settings.backcover_image_path,
        ),
    ] {
        let Some(path) = path.as_ref().filter(|path| !path.is_empty()) else {
            continue;
        };
        match upload_id(project_id, path) {
            // uploads are stored under their id, the original filename isn't kept
            Some(id) => values.set(
                name,
                FieldValue::Files(vec![UploadedFile {
                    id,
                    filename: id.to_string(),
                }]),
            ),
            None => insert_unique(custom_fields, column, path),
        }
    }
    values.set(
        ADD_SOFT_HYPHENS,
        FieldValue::Bool(project_settings.add_soft_hyphens),
    );
    values.into_field_values()
}

/// Inserts `value` as custom field `key`, or `key_2`, `key_3`, … if the project already has a
/// custom field `key`.
fn insert_unique(custom_fields: &mut HashMap<String, JsonValue>, key: &str, value: &str) {
    let key = (1..)
        .map(|n| match n {
            1 => key.to_string(),
            n => format!("{key}_{n}"),
        })
        .find(|key| !custom_fields.contains_key(key))
        .expect("there is a free key");
    custom_fields.insert(key, JsonValue::from(value));
}

/// Id of a file uploaded to the project `project_id`, stored either as the bare id or as its API
/// path (`/api/projects/<project_id>/uploads/<id>`)
fn upload_id(project_id: Uuid, path: &str) -> Option<Uuid> {
    let id = match path.strip_prefix(&format!("/api/projects/{project_id}/uploads/")) {
        Some(id) => id,
        None => path,
    };
    Uuid::parse_str(id).ok()
}

/// Converts a section and (recursively) its sub sections. Sections without an id (only
/// unsaved ones) are skipped.
fn section(section: &OldSection) -> Option<Section> {
    let id = section.id?;
    let metadata = &section.metadata;
    let mut custom_fields = metadata.custom_fields.clone();
    let mut values = Values::default();

    values.text(TITLE, Some(&metadata.title));
    values.text(
        TOC_TITLE_SUBTITLE_OVERRIDE,
        metadata.toc_title_subtitle_override.as_deref(),
    );
    values.text(SUBTITLE, metadata.subtitle.as_deref());
    values.persons(AUTHORS, &metadata.authors);
    values.persons(EDITORS, &metadata.editors);
    values.text(WEB_URL, metadata.web_url.as_deref());
    values.list(IDENTIFIERS, identifier_rows(&metadata.identifiers));
    values.date(PUBLISHED, metadata.published);
    if let Some(last_changed) = metadata.last_changed {
        values.set(LAST_CHANGED, FieldValue::DateTime(last_changed));
    }
    if let Some(language) = &metadata.lang {
        values.set(LANGUAGE, FieldValue::Languages(vec![*language]));
    }
    values.set(VISIBLE_IN_TOC, FieldValue::Bool(section.visible_in_toc));
    values.list(
        CSS_CLASSES,
        section
            .css_classes
            .iter()
            .filter(|class| !class.is_empty())
            .map(|class| row([(CSS_CLASS, FieldValue::Text(class.clone()))]))
            .collect(),
    );
    take_wordpress_fields(&mut custom_fields, &mut values);
    values.list(CUSTOM_FIELDS, custom_field_rows(custom_fields));
    values.set(CONTENT, FieldValue::Yrs(id));

    Some(Section {
        id,
        view: SECTION_VIEW.to_string(),
        values: values.into_field_values(),
        sub_sections: HashMap::new(),
        children: section
            .sub_sections
            .iter()
            .filter_map(self::section)
            .collect(),
    })
}

/// Moves the metadata the WordPress import stored in `custom_fields` into the fields with the
/// matching roles. What doesn't fit (e.g. `wp_categories`) stays in `custom_fields`.
fn take_wordpress_fields(custom_fields: &mut HashMap<String, JsonValue>, values: &mut Values) {
    if let Some(JsonValue::String(slug)) = custom_fields.get("wp_slug") {
        values.text(WP_SLUG, Some(slug));
        custom_fields.remove("wp_slug");
    }

    if let Some(JsonValue::Array(tags)) = custom_fields.get("wp_tags") {
        let keywords: Option<Vec<Keyword>> = tags
            .iter()
            .map(|tag| match tag {
                JsonValue::Number(id) => Some(id.to_string()),
                JsonValue::String(tag) => Some(tag.clone()),
                _ => None,
            })
            .map(|title| title.map(|title| Keyword { title, gnd: None }))
            .collect();
        if let Some(keywords) = keywords {
            values.keywords(WP_TAGS, keywords);
            custom_fields.remove("wp_tags");
        }
    }

    let Some(JsonValue::Object(acf)) = custom_fields.get_mut("wp_acf") else {
        return;
    };
    for (key, field) in [
        ("doi", DOI),
        ("copyright", COPYRIGHT),
        ("subheadline", SUBTITLE),
    ] {
        match acf.get(key) {
            Some(JsonValue::String(text)) if !text.is_empty() => {
                // keep the subheadline if the section already has a different subtitle
                match values.0.get(field) {
                    Some(FieldValue::Text(existing)) if existing == text => {}
                    Some(_) => continue,
                    None => values.text(field, Some(text)),
                }
                acf.remove(key);
            }
            _ => {}
        }
    }
    let only_empty = acf.values().all(|value| {
        matches!(value, JsonValue::Null | JsonValue::Bool(false)) || value.as_str() == Some("")
    });
    if only_empty {
        custom_fields.remove("wp_acf");
    }
}

fn row<const N: usize>(values: [(&str, FieldValue); N]) -> FieldValues {
    FieldValues(
        values
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
    )
}

fn identifier_rows(identifiers: &[Identifier]) -> Vec<FieldValues> {
    identifiers
        .iter()
        .map(|identifier| {
            let mut values = Values::default();
            if let Some(id) = identifier.id {
                values.set(IDENTIFIER_ID, FieldValue::Text(id.to_string()));
            }
            values.text(IDENTIFIER_NAME, Some(&identifier.name));
            values.set(
                IDENTIFIER_TYPE,
                FieldValue::Choice(identifier_type_choice(&identifier.identifier_type)),
            );
            values.text(IDENTIFIER_VALUE, Some(&identifier.value));
            values.into_field_values()
        })
        .collect()
}

fn selected(name: &str) -> ChoiceValue {
    ChoiceValue::Selected {
        name: name.to_string(),
    }
}

/// The option names are [`IDENTIFIER_TYPES`]
fn identifier_type_choice(identifier_type: &IdentifierType) -> ChoiceValue {
    match identifier_type {
        IdentifierType::DOI => selected("doi"),
        IdentifierType::ISBN => selected("isbn"),
        IdentifierType::ISSN => selected("issn"),
        IdentifierType::URL => selected("url"),
        IdentifierType::URN => selected("urn"),
        IdentifierType::ORCID => selected("orcid"),
        IdentifierType::ROR => selected("ror"),
        IdentifierType::GND => selected("gnd"),
        IdentifierType::Other(text) => ChoiceValue::Other { text: text.clone() },
    }
}

/// The option names are [`LICENSES`]
fn license_choice(license: &License) -> ChoiceValue {
    match license {
        License::CC0 => selected("cc0"),
        License::CC_BY_4 => selected("cc_by_4"),
        License::CC_BY_SA_4 => selected("cc_by_sa_4"),
        License::CC_BY_ND_4 => selected("cc_by_nd_4"),
        License::CC_BY_NC_4 => selected("cc_by_nc_4"),
        License::CC_BY_NC_SA_4 => selected("cc_by_nc_sa_4"),
        License::CC_BY_NC_ND_4 => selected("cc_by_nc_nd_4"),
        License::Other(text) => ChoiceValue::Other { text: text.clone() },
    }
}

/// One `key`/`value` row per custom field, ordered by key. Strings are stored as they are (empty
/// ones too, as an empty value is different from none), other values as JSON.
fn custom_field_rows(custom_fields: HashMap<String, JsonValue>) -> Vec<FieldValues> {
    let mut custom_fields: Vec<_> = custom_fields.into_iter().collect();
    custom_fields.sort_by(|a, b| a.0.cmp(&b.0));
    custom_fields
        .into_iter()
        .map(|(key, value)| {
            let value = match value {
                JsonValue::String(text) => text,
                value => value.to_string(),
            };
            let mut values = Values::default();
            values.text(CUSTOM_FIELD_KEY, Some(&key));
            values.set(CUSTOM_FIELD_VALUE, FieldValue::Text(value));
            values.into_field_values()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repositories::users;
    use crate::projects::api::get::integration_tests::dummy_settings;
    use crate::storage::project_storage::sections::SectionMetadata;
    use chrono::NaiveDate;
    use language::Language;
    use serde_json::json;

    fn old_section(title: &str, sub_sections: Vec<OldSection>) -> OldSection {
        OldSection {
            id: Some(Uuid::new_v4()),
            css_classes: vec![],
            sub_sections,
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

    fn project_settings() -> ProjectSettingsV5 {
        ProjectSettingsV5 {
            toc_enabled: true,
            csl_style: None,
            csl_language_code: None,
            metadata_page_additional_html: None,
            cover_image_path: None,
            backcover_image_path: None,
            add_soft_hyphens: false,
        }
    }

    fn get<'a>(values: &'a FieldValues, name: &str) -> Option<&'a FieldValue> {
        values.0.get(name)
    }

    fn text(value: &str) -> FieldValue {
        FieldValue::Text(value.to_string())
    }

    fn custom_field(key: &str, value: &str) -> FieldValues {
        row([
            (CUSTOM_FIELD_KEY, text(key)),
            (CUSTOM_FIELD_VALUE, text(value)),
        ])
    }

    #[test]
    fn converts_metadata_and_settings() {
        let person = Uuid::new_v4();
        let identifier_id = Uuid::new_v4();
        let metadata = ProjectMetadataV5 {
            title: "Book".to_string(),
            subtitle: Some(String::new()),
            authors: Some(vec![
                PersonUuidOrString::PersonUuid(person),
                PersonUuidOrString::NameString("Jane".to_string()),
            ]),
            identifiers: Some(vec![Identifier {
                id: Some(identifier_id),
                name: "Local".to_string(),
                value: "42".to_string(),
                identifier_type: IdentifierType::Other("local".to_string()),
            }]),
            published: NaiveDate::from_ymd_opt(2026, 1, 2),
            languages: Some(vec![Language::from_tag("de-DE").unwrap()]),
            number_of_pages: Some(120),
            license: Some(License::CC_BY_SA_4),
            custom_fields: HashMap::from([
                ("test".to_string(), json!("test23")),
                ("empty".to_string(), json!("")),
            ]),
            ..Default::default()
        };
        let project_id = Uuid::new_v4();
        let settings = ProjectSettingsV5 {
            csl_style: Some("oscola".to_string()),
            csl_language_code: Some("de-DE".to_string()),
            cover_image_path: Some("1762ee02-240b-4d54-ba85-93c9b86d244b".to_string()),
            backcover_image_path: Some(format!(
                "/api/projects/{project_id}/uploads/c63e0792-39bc-4cb2-b36b-e04547723097"
            )),
            ..project_settings()
        };
        let views = project_views(project_id, &metadata, &settings, &[]);

        let root = &views.0[METADATA_VIEW];
        assert_eq!(root.id, Uuid::new_v5(&project_id, METADATA_VIEW.as_bytes()));
        let values = &root.values;
        assert_eq!(get(values, TITLE), Some(&text("Book")));
        assert_eq!(get(values, SUBTITLE), None, "empty values are left out");
        assert_eq!(
            get(values, AUTHORS),
            Some(&FieldValue::Persons(metadata.authors.clone().unwrap()))
        );
        assert_eq!(get(values, EDITORS), None);
        assert_eq!(
            get(values, IDENTIFIERS),
            Some(&FieldValue::List(vec![row([
                (IDENTIFIER_ID, text(&identifier_id.to_string())),
                (IDENTIFIER_NAME, text("Local")),
                (
                    IDENTIFIER_TYPE,
                    FieldValue::Choice(ChoiceValue::Other {
                        text: "local".to_string()
                    })
                ),
                (IDENTIFIER_VALUE, text("42")),
            ])]))
        );
        assert_eq!(
            get(values, PUBLISHED),
            Some(&FieldValue::Date(
                NaiveDate::from_ymd_opt(2026, 1, 2).unwrap()
            ))
        );
        assert_eq!(get(values, NUMBER_OF_PAGES), Some(&FieldValue::Int(120)));
        assert_eq!(
            get(values, LICENSE),
            Some(&FieldValue::Choice(selected("cc_by_sa_4")))
        );
        assert_eq!(
            get(values, CUSTOM_FIELDS),
            Some(&FieldValue::List(vec![
                custom_field("empty", ""),
                custom_field("test", "test23"),
            ]))
        );

        let values = &views.0[SETTINGS_VIEW].values;
        assert_eq!(get(values, TOC_ENABLED), Some(&FieldValue::Bool(true)));
        assert_eq!(
            get(values, ADD_SOFT_HYPHENS),
            Some(&FieldValue::Bool(false))
        );
        assert_eq!(
            get(values, CSL_STYLE),
            Some(&FieldValue::CslStyle("oscola".to_string()))
        );
        assert_eq!(
            get(values, CSL_LANGUAGE),
            Some(&FieldValue::Languages(vec![
                Language::from_tag("de-DE").unwrap()
            ]))
        );
        let file = |id: &str| {
            Some(FieldValue::Files(vec![UploadedFile {
                id: Uuid::parse_str(id).unwrap(),
                filename: id.to_string(),
            }]))
        };
        assert_eq!(
            get(values, COVER_IMAGE).cloned(),
            file("1762ee02-240b-4d54-ba85-93c9b86d244b")
        );
        assert_eq!(
            get(values, BACKCOVER_IMAGE).cloned(),
            file("c63e0792-39bc-4cb2-b36b-e04547723097")
        );
    }

    #[test]
    fn unparsable_settings_go_to_custom_fields() {
        // an upload of another project isn't one of this project's files
        let foreign_upload = format!(
            "/api/projects/{}/uploads/{}",
            Uuid::new_v4(),
            Uuid::new_v4()
        );
        let settings = ProjectSettingsV5 {
            csl_language_code: Some("not a language!".to_string()),
            cover_image_path: Some("cover.png".to_string()),
            backcover_image_path: Some(foreign_upload.clone()),
            ..project_settings()
        };
        let metadata = ProjectMetadataV5 {
            custom_fields: HashMap::from([
                ("cover_image_path".to_string(), json!("own value")),
                ("cover_image_path_2".to_string(), json!("own value 2")),
            ]),
            ..Default::default()
        };
        let views = project_views(Uuid::new_v4(), &metadata, &settings, &[]);
        let values = &views.0[SETTINGS_VIEW].values;
        assert_eq!(get(values, CSL_LANGUAGE), None);
        assert_eq!(get(values, COVER_IMAGE), None);
        assert_eq!(get(values, BACKCOVER_IMAGE), None);
        assert_eq!(
            get(&views.0[METADATA_VIEW].values, CUSTOM_FIELDS),
            Some(&FieldValue::List(vec![
                custom_field("backcover_image_path", &foreign_upload),
                custom_field("cover_image_path", "own value"),
                custom_field("cover_image_path_2", "own value 2"),
                custom_field("cover_image_path_3", "cover.png"),
                custom_field("csl_language_code", "not a language!"),
            ]))
        );
    }

    #[test]
    fn upload_ids() {
        let project = Uuid::new_v4();
        let id = Uuid::new_v4();
        assert_eq!(upload_id(project, &id.to_string()), Some(id));
        assert_eq!(
            upload_id(project, &format!("/api/projects/{project}/uploads/{id}")),
            Some(id)
        );
        for path in [
            format!("/api/projects/{}/uploads/{id}", Uuid::new_v4()),
            format!("https://cdn.example.org/img/{id}"),
            format!("{id}/x"),
        ] {
            assert_eq!(upload_id(project, &path), None, "{path}");
        }
    }

    #[test]
    fn converts_section_tree() {
        let mut child = old_section("Child", vec![]);
        child.visible_in_toc = false;
        child.css_classes = vec!["wide".to_string()];
        child.metadata.lang = Language::from_tag("en-US");
        child.metadata.last_changed = NaiveDate::from_ymd_opt(2026, 3, 4)
            .unwrap()
            .and_hms_opt(5, 6, 7);
        let tree = vec![
            old_section("First", vec![child.clone()]),
            old_section("", vec![]),
        ];
        let views = project_views(
            Uuid::new_v4(),
            &Default::default(),
            &project_settings(),
            &tree,
        );

        let sections = &views.0[CONTENTS_VIEW].children;
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].id, tree[0].id.unwrap());
        assert_eq!(sections[0].view, SECTION_VIEW);
        assert_eq!(
            get(&sections[1].values, TITLE),
            None,
            "an empty title is no value, the title isn't required"
        );
        assert_eq!(
            get(&sections[0].values, CONTENT),
            Some(&FieldValue::Yrs(tree[0].id.unwrap()))
        );

        let converted = &sections[0].children[0];
        assert_eq!(converted.id, child.id.unwrap());
        assert_eq!(get(&converted.values, TITLE), Some(&text("Child")));
        assert_eq!(
            get(&converted.values, VISIBLE_IN_TOC),
            Some(&FieldValue::Bool(false))
        );
        assert_eq!(
            get(&converted.values, CSS_CLASSES),
            Some(&FieldValue::List(vec![row([(CSS_CLASS, text("wide"))])]))
        );
        assert_eq!(
            get(&converted.values, LAST_CHANGED),
            Some(&FieldValue::DateTime(child.metadata.last_changed.unwrap()))
        );
        assert_eq!(
            get(&converted.values, LANGUAGE),
            Some(&FieldValue::Languages(vec![
                Language::from_tag("en-US").unwrap()
            ]))
        );
    }

    #[test]
    fn maps_wordpress_custom_fields() {
        let mut section = old_section("Post", vec![]);
        section.metadata.subtitle = Some("Own subtitle".to_string());
        section.metadata.custom_fields = serde_json::from_value(json!({
            "wp_slug": "der-schleichende-tod",
            "wp_tags": [2803, 8617],
            "wp_categories": [17265, 481],
            "wp_acf": {
                "doi": "10.17176/20261105-134017-0", "link": "", "image": false, "titel": "",
                "copyright": null, "subheadline": "Imported subheadline", "crossref_doi": null
            }
        }))
        .unwrap();
        let views = project_views(
            Uuid::new_v4(),
            &Default::default(),
            &project_settings(),
            &[section],
        );
        let values = &views.0[CONTENTS_VIEW].children[0].values;

        assert_eq!(get(values, WP_SLUG), Some(&text("der-schleichende-tod")));
        assert_eq!(
            get(values, WP_TAGS),
            Some(&FieldValue::GndTags(vec![
                Keyword {
                    title: "2803".to_string(),
                    gnd: None
                },
                Keyword {
                    title: "8617".to_string(),
                    gnd: None
                },
            ]))
        );
        assert_eq!(get(values, DOI), Some(&text("10.17176/20261105-134017-0")));
        assert_eq!(get(values, COPYRIGHT), None);
        assert_eq!(get(values, SUBTITLE), Some(&text("Own subtitle")));
        // the subheadline differs from the subtitle, so it is kept in wp_acf
        assert_eq!(
            get(values, CUSTOM_FIELDS),
            Some(&FieldValue::List(vec![
                custom_field(
                    "wp_acf",
                    r#"{"copyright":null,"crossref_doi":null,"image":false,"link":"","subheadline":"Imported subheadline","titel":""}"#
                ),
                custom_field("wp_categories", "[17265,481]"),
            ]))
        );
    }

    #[test]
    fn wordpress_subheadline_becomes_subtitle() {
        let mut section = old_section("Post", vec![]);
        section.metadata.custom_fields = serde_json::from_value(json!({
            "wp_acf": { "doi": null, "link": "", "image": false, "subheadline": "Sub" }
        }))
        .unwrap();
        let views = project_views(
            Uuid::new_v4(),
            &Default::default(),
            &project_settings(),
            &[section],
        );
        let values = &views.0[CONTENTS_VIEW].children[0].values;
        assert_eq!(get(values, SUBTITLE), Some(&text("Sub")));
        assert_eq!(
            get(values, CUSTOM_FIELDS),
            None,
            "an empty wp_acf is dropped"
        );
    }

    #[sqlx::test]
    async fn migrates_templates_and_projects(pool: PgPool) -> sqlx::Result<()> {
        let settings = Settings {
            data_path: std::env::temp_dir()
                .join(format!("vb-v2-migration-test-{}", Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
            ..dummy_settings()
        };
        let team = users::ensure_default_team(&pool).await.unwrap();
        // a template from before v2, without layout
        let template: Uuid = sqlx::query_scalar(
            "INSERT INTO project_templates (name, owner_team_id) VALUES ('Old', $1) RETURNING id",
        )
        .bind(team)
        .fetch_one(&pool)
        .await?;
        let project = Uuid::new_v4();
        projects::insert(&pool, project, "Book", None, Some(template), None, team)
            .await
            .unwrap();
        let without_template = Uuid::new_v4();
        projects::insert(&pool, without_template, "Orphan", None, None, None, team)
            .await
            .unwrap();
        let mut root = old_section("Chapter", vec![]);
        root.metadata.authors = vec![PersonUuidOrString::NameString("Jane".to_string())];
        sections::insert_at_end(&pool, &settings, project, None, &root)
            .await
            .unwrap();
        let mut child = old_section("Sub chapter", vec![]);
        sections::insert_at_end(&pool, &settings, project, root.id, &child)
            .await
            .unwrap();

        migrate_to_v2(&pool, &settings).await.unwrap();

        assert!(
            templates::get_layout(&pool, template)
                .await
                .unwrap()
                .is_some()
        );
        let views = projects::get_views(&pool, project).await.unwrap().unwrap();
        assert_eq!(
            get(&views.0[METADATA_VIEW].values, TITLE),
            Some(&text("Book"))
        );
        let chapter = &views.0[CONTENTS_VIEW].children[0];
        assert_eq!(chapter.id, root.id.unwrap());
        assert_eq!(
            get(&chapter.values, AUTHORS),
            Some(&FieldValue::Persons(root.metadata.authors.clone()))
        );
        assert_eq!(chapter.children[0].id, child.id.unwrap());
        assert!(
            projects::get_views(&pool, without_template)
                .await
                .unwrap()
                .is_some()
        );

        // a second run changes nothing
        assert!(!sync_project(&pool, project).await.unwrap());
        migrate_to_v2(&pool, &settings).await.unwrap();
        assert_eq!(
            projects::get_views(&pool, project).await.unwrap().unwrap(),
            views
        );

        // edits of the old data are picked up by the next run
        child.metadata.title = "Renamed".to_string();
        sections::update_metadata(&pool, child.id.unwrap(), &child)
            .await
            .unwrap();
        migrate_to_v2(&pool, &settings).await.unwrap();
        let views = projects::get_views(&pool, project).await.unwrap().unwrap();
        assert_eq!(
            get(
                &views.0[CONTENTS_VIEW].children[0].children[0].values,
                TITLE
            ),
            Some(&text("Renamed"))
        );

        // the layout is committed to the template's repository
        let repo = git2::Repository::open_bare(settings.template_git_dir(template)).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.message(), Ok("Migrate to v2 template layout"));
        let _ = std::fs::remove_dir_all(&settings.data_path);
        Ok(())
    }

    #[sqlx::test]
    async fn new_templates_get_the_legacy_layout(pool: PgPool) -> sqlx::Result<()> {
        let team = users::ensure_default_team(&pool).await.unwrap();
        let template = templates::insert(&pool, team, "New", "").await.unwrap();
        assert!(
            templates::set_missing_layouts(&pool)
                .await
                .unwrap()
                .is_empty()
        );
        let layout = templates::get_layout(&pool, template)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(layout.root_views, legacy_layout().root_views);
        Ok(())
    }
}
