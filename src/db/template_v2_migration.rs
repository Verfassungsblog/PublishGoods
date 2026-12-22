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
//! Runs at startup (see `main.rs`) and is idempotent: a project is converted once, marked by
//! `projects.v2_migrated`. Since then the old tables are read only.

use crate::db::repositories::{DbError, persons, project_sections, projects, sections, templates};
use crate::import::processing::{custom_field_rows, sanitize_html};
use crate::import::wordpress::WpFields;
use crate::settings::Settings;
use crate::storage::project_storage::current::{PersonUuidOrString, ProjectMetadataV5};
use crate::storage::project_storage::sections::Section as OldSection;
use crate::templates_editor::git;
use crate::templates_editor::legacy_template::*;
use crate::templates_editor::template::{
    ChoiceValue, FieldValue, FieldValues, ProjectViews, Section, UploadedFile, describe_errors,
};
use crate::templates_editor::values;
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;
use vb_exchange::projects::{Identifier, IdentifierType, Keyword, License, ProjectSettingsV5};

/// Gives every template without a layout the legacy layout, and converts the old data of every
/// project that isn't converted yet. A project whose conversion fails stays hidden (see
/// `projects.v2_migrated`) and is tried again at the next start.
pub async fn migrate_to_v2(pool: &PgPool, settings: &Settings) -> Result<(), DbError> {
    if let Err(errors) = legacy_layout().validate() {
        panic!(
            "The legacy template layout is invalid: {}",
            describe_errors(&errors)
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

    let mut migrated = 0;
    for project_id in projects::list_ids_not_migrated(pool).await? {
        match migrate_project(pool, project_id).await {
            Ok(true) => migrated += 1,
            Ok(false) => {}
            Err(e) => {
                error!("Couldn't migrate project {project_id} to v2, it stays hidden: {e:?}");
                // one project must not keep the others from being migrated (and the server
                // from starting)
                if let Err(e) = projects::set_migration_error(pool, project_id, &e.to_string()).await
                {
                    error!("Couldn't store the migration error of project {project_id}: {e:?}");
                }
            }
        }
    }
    info!("Migrated {migrated} projects to v2 sections.");
    Ok(())
}

/// Converts the old data of a project into v2 sections, returns `false` if it is converted
/// already (e.g. by another instance in the meantime).
async fn migrate_project(pool: &PgPool, project_id: Uuid) -> Result<bool, DbError> {
    let mut views = build_project_views(pool, project_id).await?;

    let mut tx = pool.begin().await?;
    // lock the row, so a concurrent migration (another instance) can't interleave
    if project_sections::lock_project(&mut tx, project_id).await? {
        return Ok(false);
    }

    let ids: Vec<Uuid> = views
        .0
        .values()
        .flat_map(project_sections::tree_person_ids)
        .collect();
    let linkable = persons::linkable_ids(&mut *tx, &ids, project_id).await?;
    let names = project_sections::person_names(&mut *tx, &ids).await?;
    for section in views.0.values_mut() {
        for id in project_sections::replace_unlinkable_persons(section, &linkable, &names) {
            error!(
                "Project {project_id} references the person {id}, which is missing or belongs to \
                 another team, it is kept as name only."
            );
        }
    }

    let layout = project_sections::layout_for(&mut *tx, project_id).await?;
    values::reconcile(&layout, &mut views);
    for (slot, section) in &views.0 {
        project_sections::insert_tree(&mut tx, project_id, None, Some(slot), 0.0, section).await?;
    }
    projects::set_migrated(&mut *tx, project_id).await?;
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
    // the abstracts became HTML fields
    values.text(
        SHORT_ABSTRACT,
        metadata.short_abstract.as_deref().map(html_of).as_deref(),
    );
    values.text(
        LONG_ABSTRACT,
        metadata.long_abstract.as_deref().map(html_of).as_deref(),
    );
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

/// The old abstracts were edited as plain text, but imports may have put HTML into them: text
/// that contains tags is sanitized, other text escaped with its line breaks kept.
fn html_of(text: &str) -> String {
    let has_tag = text.match_indices('<').any(|(i, _)| {
        text[i + 1..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '/')
    });
    if has_tag {
        return sanitize_html(text);
    }
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace("\r\n", "\n")
        .replace('\n', "<br>")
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
    // the v2 export has no soft hyphenation (yet), the setting is kept so it isn't lost
    if project_settings.add_soft_hyphens {
        insert_unique(custom_fields, "add_soft_hyphens", "true");
    }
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
    values.into_field_values()
}

/// Inserts `value` as custom field `key`, or `key_2`, `key_3`, … if the project already has a
/// custom field `key`.
fn insert_unique(custom_fields: &mut HashMap<String, JsonValue>, key: &str, value: &str) {
    let key = values::free_key(key, |key| custom_fields.contains_key(key));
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
    let wp = WpFields::take(custom_fields);
    values.text(WP_SLUG, wp.slug.as_deref());
    values.keywords(
        WP_TAGS,
        wp.tags
            .into_iter()
            .map(|title| Keyword { title, gnd: None })
            .collect(),
    );
    values.text(DOI, wp.doi.as_deref());
    values.text(COPYRIGHT, wp.copyright.as_deref());
    if let Some(subheadline) = wp.subheadline {
        match values.0.get(SUBTITLE) {
            None => values.text(SUBTITLE, Some(&subheadline)),
            Some(FieldValue::Text(subtitle)) if *subtitle == subheadline => {}
            // the section has a different subtitle, the subheadline is kept
            Some(_) => {
                let acf = custom_fields
                    .entry("wp_acf".to_string())
                    .or_insert_with(|| JsonValue::Object(Default::default()));
                if let JsonValue::Object(acf) = acf {
                    acf.insert("subheadline".to_string(), JsonValue::String(subheadline));
                }
            }
        }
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
    fn plain_text_abstracts_become_html() {
        assert_eq!(
            html_of("a < b & c\nnext <3"),
            "a &lt; b &amp; c<br>next &lt;3"
        );
        assert_eq!(
            html_of("<p>imported <img src=x onerror=alert(1)></p>"),
            r#"<p>imported <img src="x"></p>"#
        );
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
                custom_field("wp_acf", r#"{"subheadline":"Imported subheadline"}"#),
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
        // projects from before v2
        sqlx::query("UPDATE projects SET v2_migrated = false")
            .execute(&pool)
            .await?;

        migrate_to_v2(&pool, &settings).await.unwrap();

        assert_eq!(
            templates::get_layout(&pool, template)
                .await
                .unwrap()
                .root_views,
            legacy_layout().root_views
        );
        let views = project_sections::get_tree(&pool, project).await.unwrap();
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
        assert_eq!(
            project_sections::project_of_doc(&pool, child.id.unwrap())
                .await
                .unwrap(),
            Some(project),
            "the content document keeps the id of the old section"
        );
        assert!(
            project_sections::has_sections(&pool, without_template)
                .await
                .unwrap()
        );

        // a second run migrates nothing and changes nothing
        assert!(
            projects::list_ids_not_migrated(&pool)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!migrate_project(&pool, project).await.unwrap());
        child.metadata.title = "Renamed".to_string();
        sections::update_metadata(&pool, child.id.unwrap(), &child)
            .await
            .unwrap();
        migrate_to_v2(&pool, &settings).await.unwrap();
        assert_eq!(
            project_sections::get_tree(&pool, project).await.unwrap(),
            views
        );

        // the layout is committed to the template's repository
        let repo = git2::Repository::open_bare(settings.template_git_dir(template)).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.message(), Ok("Migrate to v2 template layout"));
        let _ = std::fs::remove_dir_all(&settings.data_path);
        Ok(())
    }

    #[sqlx::test]
    async fn failed_migrations_stay_hidden_and_are_retried(pool: PgPool) -> sqlx::Result<()> {
        let settings = Settings {
            data_path: std::env::temp_dir()
                .join(format!("vb-v2-migration-test-{}", Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
            ..dummy_settings()
        };
        let team = users::ensure_default_team(&pool).await.unwrap();
        let template = templates::insert(&pool, team, "Broken", "").await.unwrap();
        let project = Uuid::new_v4();
        projects::insert(&pool, project, "Book", None, Some(template), None, team)
            .await
            .unwrap();
        let legacy = old_section("Chapter", vec![]);
        sections::insert_at_end(&pool, &settings, project, None, &legacy)
            .await
            .unwrap();
        sqlx::query("UPDATE projects SET v2_migrated = false")
            .execute(&pool)
            .await?;
        // a layout that can't be read makes the conversion fail
        sqlx::query("UPDATE project_templates SET layout = '{\"broken\": true}' WHERE id = $1")
            .bind(template)
            .execute(&pool)
            .await?;

        migrate_to_v2(&pool, &settings).await.unwrap();
        let error: Option<String> =
            sqlx::query_scalar("SELECT v2_migration_error FROM projects WHERE id = $1")
                .bind(project)
                .fetch_one(&pool)
                .await?;
        assert!(error.is_some());
        assert!(
            !project_sections::has_sections(&pool, project)
                .await
                .unwrap()
        );
        // the documents of the old sections are deleted with the project
        assert_eq!(
            project_sections::all_doc_ids(&pool, project).await.unwrap(),
            vec![legacy.id.unwrap()]
        );
        // hidden: no access, and nothing creates empty sections for it
        assert!(
            crate::permissions::resource_team_id(
                &pool,
                crate::permissions::ResourceType::Project,
                project
            )
            .await
            .is_err()
        );
        assert!(matches!(
            project_sections::reconcile(&pool, project, legacy_layout()).await,
            Err(DbError::Conflict(_))
        ));
        assert!(
            !project_sections::has_sections(&pool, project)
                .await
                .unwrap()
        );

        // the next start converts it once the cause is fixed
        templates::set_layout(&pool, template, &legacy_layout())
            .await
            .unwrap();
        migrate_to_v2(&pool, &settings).await.unwrap();
        assert!(
            projects::list_ids_not_migrated(&pool)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            project_sections::has_sections(&pool, project)
                .await
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(&settings.data_path);
        Ok(())
    }

    #[sqlx::test]
    async fn missing_persons_become_names(pool: PgPool) -> sqlx::Result<()> {
        let team = users::ensure_default_team(&pool).await.unwrap();
        let project = Uuid::new_v4();
        projects::insert(&pool, project, "Book", None, None, None, team)
            .await
            .unwrap();
        let missing = Uuid::new_v4();
        // a link from before the scope checks, to a person of another team
        let other_team: Uuid =
            sqlx::query_scalar("INSERT INTO teams (name) VALUES ('Elsewhere') RETURNING id")
                .fetch_one(&pool)
                .await?;
        let foreign = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO persons (id, first_names, last_names, owner_team_id)
             VALUES ($1, 'Ada', 'Lovelace', $2)",
        )
        .bind(foreign)
        .bind(other_team)
        .execute(&pool)
        .await?;
        // and a link from before the foreign keys, to a person that doesn't exist (any more)
        sqlx::query("ALTER TABLE persons_projects DISABLE TRIGGER ALL")
            .execute(&pool)
            .await?;
        for (position, person) in [missing, foreign].into_iter().enumerate() {
            sqlx::query(
                "INSERT INTO persons_projects (project_id, person_id, role, position) VALUES ($1, $2, 'author', $3)",
            )
            .bind(project)
            .bind(person)
            .bind(position as i32)
            .execute(&pool)
            .await?;
        }
        sqlx::query("ALTER TABLE persons_projects ENABLE TRIGGER ALL")
            .execute(&pool)
            .await?;
        sqlx::query("UPDATE projects SET v2_migrated = false")
            .execute(&pool)
            .await?;

        assert!(migrate_project(&pool, project).await.unwrap());
        let views = project_sections::get_tree(&pool, project).await.unwrap();
        assert_eq!(
            get(&views.0[METADATA_VIEW].values, AUTHORS),
            Some(&FieldValue::Persons(vec![
                PersonUuidOrString::NameString(format!("Unknown person ({missing})")),
                PersonUuidOrString::NameString("Ada Lovelace".to_string()),
            ]))
        );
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
        let layout = templates::get_layout(&pool, template).await.unwrap();
        assert_eq!(layout.root_views, legacy_layout().root_views);
        Ok(())
    }
}
