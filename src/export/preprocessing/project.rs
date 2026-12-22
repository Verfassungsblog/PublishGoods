//! Prepares the content of a project ([`ProjectViews`] of a [`TemplateLayout`]) as context of
//! the Handlebars templates ([`PreparedProjectV2`], see there for its shape).
//!
//! Settings are found through the layout, not by field name: the CSL style through
//! [`values::csl_style_field`], the citation language the `CitationLanguage` role (else the
//! `Language` role of the root sections). Sections and values that don't fit the layout are left
//! out.

use super::citations::render_citations;
use super::content::{render_content_block, unescape_html};
use crate::db::repositories::{persons, project_sections};
use crate::db::section_content;
use crate::settings::Settings;
use crate::storage::project_storage::current::{Bibliography, PersonUuidOrString};
use crate::storage::project_storage::sections::content::current::decode_yjs_content;
use crate::templates_editor::template::{
    ChoiceValue, Field, FieldRole, FieldType, FieldValue, FieldValues, ProjectViews, Section,
    SelectOption, TemplateLayout,
};
use crate::templates_editor::values::{self, Placement};
use crate::utils::csl::CslData;
use async_recursion::async_recursion;
use std::collections::HashMap;
use std::path::Path;
use uuid::Uuid;
use vb_exchange::projects::{
    DetailedDate, Person, PersonOrString, PreparedChoice, PreparedContent, PreparedEndnote,
    PreparedFile, PreparedProjectInfo, PreparedProjectV2, PreparedSectionV2, PreparedValue,
    PreparedValues,
};

/// Where the binary states of the yrs documents of block editors come from
pub enum DocSource {
    /// The document files of the instance (see [`section_content`]), for projects in the database
    Files(Box<Settings>),
    /// In memory, for projects that only exist in memory (external rendering jobs)
    Memory(HashMap<Uuid, Vec<u8>>),
}

impl DocSource {
    async fn read(&self, id: Uuid) -> std::io::Result<Vec<u8>> {
        match self {
            DocSource::Files(settings) => section_content::read(settings, id).await,
            DocSource::Memory(docs) => Ok(docs.get(&id).cloned().unwrap_or_default()),
        }
    }
}

/// A project to export
pub struct ExportProject {
    pub info: PreparedProjectInfo,
    pub layout: TemplateLayout,
    pub views: ProjectViews,
    pub bibliography: Bibliography,
}

/// Everything besides the project needed for preparing it
pub struct PrepareContext<'a> {
    pub pool: &'a sqlx::PgPool,
    pub csl_data: &'a CslData,
    pub docs: &'a DocSource,
    pub uploads_dir: &'a Path,
    /// Persons that don't exist in the database, consulted first
    pub in_memory_persons: &'a HashMap<Uuid, Person>,
    /// Only these children of the root sections (with their descendants) are exported, all if
    /// `None`. The values of the root sections are always exported.
    pub filter: Option<&'a [Uuid]>,
}

struct Preparer<'a> {
    ctx: &'a PrepareContext<'a>,
    layout: &'a TemplateLayout,
    citations: HashMap<String, String>,
    /// The persons referenced by the project, loaded up front
    persons: HashMap<Uuid, Person>,
    warnings: Vec<String>,
    /// Persons of every persons field by field name, in order of appearance
    aggregated: HashMap<String, Vec<PersonOrString>>,
}

pub async fn prepare_project(
    project: ExportProject,
    ctx: &PrepareContext<'_>,
) -> PreparedProjectV2 {
    let layout = &project.layout;
    // keyed by slot, which is the root view the section was created for
    let roots: Vec<(&String, &Section)> = layout
        .root_views
        .iter()
        .filter_map(|name| project.views.0.get_key_value(name))
        .filter(|(slot, section)| {
            !values::orphaned(layout, &section.view, Placement::Root { slot })
        })
        .collect();

    let csl_style = values::csl_style_field(layout).and_then(|(root, field)| {
        match field.get(project.views.0.get(root)?)? {
            FieldValue::CslStyle(style) if !style.is_empty() => Some(style.clone()),
            _ => None,
        }
    });
    let root_languages = |role| match values::root_role_field(layout, role)
        .and_then(|(root, field)| field.get(project.views.0.get(root)?))
    {
        Some(FieldValue::Languages(languages)) => languages.first().copied(),
        _ => None,
    };
    let language = root_languages(FieldRole::Language);
    let citation_language = root_languages(FieldRole::CitationLanguage).or(language);
    let citations = render_citations(
        &project.bibliography,
        csl_style.as_deref(),
        citation_language.map(|l| l.as_tag()),
        ctx.csl_data,
    );

    // persons of the database are loaded at once
    let mut person_ids: Vec<Uuid> = roots
        .iter()
        .flat_map(|(_, section)| project_sections::tree_person_ids(section))
        .filter(|id| !ctx.in_memory_persons.contains_key(id))
        .collect();
    person_ids.sort();
    person_ids.dedup();
    let mut warnings = vec![];
    let persons = persons::get_many(ctx.pool, project.info.id, &person_ids)
        .await
        .unwrap_or_else(|e| {
            warnings.push(format!("The persons couldn't be loaded: {e}"));
            HashMap::new()
        });

    let mut preparer = Preparer {
        ctx,
        layout,
        citations,
        persons,
        warnings,
        aggregated: HashMap::new(),
    };

    let mut views = HashMap::new();
    for (slot, root) in roots {
        let prepared = preparer.section(root, ctx.filter).await;
        views.insert(slot.clone(), prepared);
    }

    let mut aggregated = preparer.aggregated;
    for persons in aggregated.values_mut() {
        // `Ord` only compares last names, so duplicates aren't necessarily adjacent after sorting
        let mut unique = Vec::with_capacity(persons.len());
        for person in persons.drain(..) {
            if !unique.contains(&person) {
                unique.push(person);
            }
        }
        unique.sort();
        *persons = unique;
    }

    PreparedProjectV2 {
        project: project.info,
        views,
        aggregated,
        warnings: preparer.warnings,
    }
}

impl Preparer<'_> {
    /// Only the children in `filter` are prepared, if given
    #[async_recursion]
    async fn section(
        &mut self,
        section: &Section,
        filter: Option<&'async_recursion [Uuid]>,
    ) -> PreparedSectionV2 {
        let layout = self.layout;
        let view = layout
            .view(&section.view)
            .expect("only sections of known views are prepared");

        let values = values::compatible_values(&view.fields, &section.values);
        for field in values::missing_required(view, &values) {
            let title = values::section_title(layout, section);
            self.warnings.push(format!(
                "`{title}` ({}): the required field `{field}` has no value",
                section.view
            ));
        }
        let prepared = self.values(&view.fields, &values).await;

        let mut sub = HashMap::new();
        for (slot, sub_section) in &section.sub_sections {
            let placement = Placement::Sub {
                parent_view: &section.view,
                slot,
            };
            if !values::orphaned(layout, &sub_section.view, placement) {
                sub.insert(slot.clone(), self.section(sub_section, None).await);
            }
        }
        let mut children = vec![];
        for child in &section.children {
            let placement = Placement::Child {
                parent_view: &section.view,
            };
            if filter.is_none_or(|filter| filter.contains(&child.id))
                && !values::orphaned(layout, &child.view, placement)
            {
                children.push(self.section(child, None).await);
            }
        }

        PreparedSectionV2 {
            id: section.id,
            view: section.view.clone(),
            values: prepared,
            sub,
            children,
        }
    }

    /// Prepares values that fit `fields` (see `values::compatible_values`)
    #[async_recursion]
    async fn values(&mut self, fields: &[Field], values: &FieldValues) -> PreparedValues {
        let mut prepared = PreparedValues::new();
        for field in fields {
            let Some(value) = values.0.get(&field.name) else {
                continue;
            };
            if let Some(value) = self.value(field, value).await {
                prepared.insert(field.name.clone(), value);
            }
        }
        prepared
    }

    async fn value(&mut self, field: &Field, value: &FieldValue) -> Option<PreparedValue> {
        Some(match value {
            FieldValue::Text(text) | FieldValue::CslStyle(text) | FieldValue::Ddc(text) => {
                PreparedValue::Text(text.clone())
            }
            FieldValue::Int(int) => PreparedValue::Int(*int),
            FieldValue::Float(float) => PreparedValue::Float(*float),
            FieldValue::Bool(bool) => PreparedValue::Bool(*bool),
            FieldValue::Date(date) => PreparedValue::Date(DetailedDate::from(*date)),
            FieldValue::DateTime(date_time) => PreparedValue::DateTime((*date_time).into()),
            FieldValue::Time(time) => PreparedValue::Time((*time).into()),
            FieldValue::Choice(choice) => PreparedValue::Choice(prepared_choice(field, choice)),
            FieldValue::Choices(choices) => PreparedValue::Choices(
                choices
                    .iter()
                    .map(|choice| prepared_choice(field, choice))
                    .collect(),
            ),
            FieldValue::Yrs(id) => PreparedValue::Content(self.content(*id).await),
            FieldValue::Files(files) => PreparedValue::Files(
                files
                    .iter()
                    .map(|file| PreparedFile {
                        id: file.id,
                        filename: file.filename.clone(),
                        path: format!("uploads/{}", file.id),
                    })
                    .collect(),
            ),
            FieldValue::Group(values) => {
                let FieldType::FieldGroup { fields, .. } = &field.field_type else {
                    return None;
                };
                PreparedValue::Group(self.values(fields, values).await)
            }
            FieldValue::List(rows) => {
                let FieldType::List { fields, .. } = &field.field_type else {
                    return None;
                };
                let mut prepared = Vec::with_capacity(rows.len());
                for row in rows {
                    prepared.push(self.values(fields, row).await);
                }
                PreparedValue::List(prepared)
            }
            FieldValue::Persons(links) => {
                let persons = self.persons(links);
                self.aggregated
                    .entry(field.name.clone())
                    .or_default()
                    .extend(persons.iter().cloned());
                PreparedValue::Persons(persons)
            }
            FieldValue::Languages(languages) => PreparedValue::Languages(languages.clone()),
            FieldValue::GndTags(tags) => PreparedValue::Keywords(tags.clone()),
        })
    }

    fn persons(&mut self, links: &[PersonUuidOrString]) -> Vec<PersonOrString> {
        let mut persons = Vec::with_capacity(links.len());
        for link in links {
            match link {
                PersonUuidOrString::PersonUuid(id) => {
                    match self
                        .ctx
                        .in_memory_persons
                        .get(id)
                        .or_else(|| self.persons.get(id))
                    {
                        Some(person) => persons.push(PersonOrString::Person(person.clone().into())),
                        None => self
                            .warnings
                            .push(format!("The person {id} couldn't be loaded")),
                    }
                }
                PersonUuidOrString::NameString(name) => {
                    persons.push(PersonOrString::NameString(name.clone()))
                }
            }
        }
        persons
    }

    /// Renders the blocks of a document, endnotes are numbered per document
    async fn content(&mut self, id: Uuid) -> PreparedContent {
        let state = self.ctx.docs.read(id).await.unwrap_or_else(|e| {
            self.warnings
                .push(format!("The document {id} couldn't be read: {e}"));
            vec![]
        });
        let blocks = decode_yjs_content(&state).unwrap_or_default();
        let mut endnote_storage: Vec<(Uuid, String)> = vec![];
        let mut prepared_blocks = Vec::with_capacity(blocks.len());
        for block in blocks {
            prepared_blocks.push(
                render_content_block(
                    block,
                    &mut endnote_storage,
                    &self.citations,
                    self.ctx.uploads_dir,
                )
                .await,
            );
        }
        PreparedContent {
            id,
            blocks: prepared_blocks,
            endnotes: endnote_storage
                .into_iter()
                .enumerate()
                .map(|(index, (id, content))| PreparedEndnote {
                    num: index + 1,
                    id,
                    content: unescape_html(&content),
                })
                .collect(),
        }
    }
}

fn prepared_choice(field: &Field, choice: &ChoiceValue) -> PreparedChoice {
    let options: &[SelectOption] = match &field.field_type {
        FieldType::Radio { options, .. } | FieldType::Select { options, .. } => options,
        _ => &[],
    };
    match choice {
        ChoiceValue::Selected { name } => PreparedChoice {
            name: Some(name.clone()),
            label: options
                .iter()
                .find(|option| &option.name == name)
                .and_then(|option| option.label.clone())
                .unwrap_or_else(|| name.clone()),
            other: false,
        },
        ChoiceValue::Other { text } => PreparedChoice {
            name: None,
            label: text.clone(),
            other: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::template_v2_migration::project_views;
    use crate::storage::project_storage::current::ProjectMetadataV5;
    use crate::storage::project_storage::sections::content::current::{BlockData, NewContentBlock};
    use crate::storage::project_storage::sections::migration::convert_contentblocks_to_yrs;
    use crate::storage::project_storage::sections::{Section as OldSection, SectionMetadata};
    use crate::templates_editor::legacy_template::legacy_layout;
    use serde_json::json;
    use vb_exchange::projects::BlockType;
    use vb_exchange::projects::ProjectSettingsV5;
    use yrs::{ReadTxn, StateVector, Transact};

    fn old_section(title: &str, text: &str, sub_sections: Vec<OldSection>) -> OldSection {
        let mut section = OldSection {
            id: Some(Uuid::new_v4()),
            css_classes: vec![],
            sub_sections,
            content: vec![],
            visible_in_toc: true,
            metadata: SectionMetadata {
                title: title.to_string(),
                toc_title_subtitle_override: None,
                subtitle: None,
                authors: vec![PersonUuidOrString::NameString(format!("Author of {title}"))],
                editors: vec![],
                web_url: None,
                identifiers: vec![],
                published: chrono::NaiveDate::from_ymd_opt(2026, 12, 18),
                last_changed: None,
                lang: None,
                custom_fields: HashMap::new(),
            },
        };
        let block = NewContentBlock::new(
            &section,
            BlockType::Paragraph,
            BlockData::Paragraph {
                text: text.to_string(),
            },
            vec![],
        );
        section.content = convert_contentblocks_to_yrs(vec![block])
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        section
    }

    fn contents(sections: &[OldSection], docs: &mut HashMap<Uuid, Vec<u8>>) {
        for section in sections {
            docs.insert(section.id.unwrap(), section.content.clone());
            contents(&section.sub_sections, docs);
        }
    }

    #[sqlx::test]
    async fn prepares_a_legacy_project_for_the_ported_paths(
        pool: sqlx::PgPool,
    ) -> sqlx::Result<()> {
        let project_id = Uuid::new_v4();
        let cover = Uuid::new_v4();
        let metadata = ProjectMetadataV5 {
            title: "Book".to_string(),
            // inserted first, sorted last
            authors: Some(vec![PersonUuidOrString::NameString("Zed Zulu".to_string())]),
            ..Default::default()
        };
        let settings = ProjectSettingsV5 {
            toc_enabled: true,
            cover_image_path: Some(cover.to_string()),
            ..Default::default()
        };
        let sections = vec![
            old_section(
                "One",
                "First text",
                vec![old_section("One.A", "Nested", vec![])],
            ),
            old_section("Two", "Second text", vec![]),
        ];
        let mut docs = HashMap::new();
        contents(&sections, &mut docs);
        let views = project_views(project_id, &metadata, &settings, &sections);
        // the CSL files of the repository
        let csl_data = CslData::new(&crate::settings::Settings {
            data_path: "data".to_string(),
            ..crate::projects::api::get::integration_tests::dummy_settings()
        });

        let project = || ExportProject {
            info: PreparedProjectInfo {
                id: project_id,
                title: "Book".to_string(),
                description: None,
                template_id: Uuid::nil(),
            },
            layout: legacy_layout(),
            views: views.clone(),
            bibliography: Bibliography {
                entries: HashMap::new(),
            },
        };
        let docs = DocSource::Memory(docs);
        let no_persons = HashMap::new();
        let ctx = |filter| PrepareContext {
            pool: &pool,
            csl_data: &csl_data,
            docs: &docs,
            uploads_dir: Path::new("/nonexistent"),
            in_memory_persons: &no_persons,
            filter,
        };
        let prepared = prepare_project(project(), &ctx(None)).await;
        let json = serde_json::to_value(&prepared).unwrap();

        assert_eq!(json["project"]["title"], "Book");
        assert_eq!(json["views"]["metadata"]["title"], "Book");
        assert_eq!(json["views"]["settings"]["toc_enabled"], true);
        assert_eq!(
            json["views"]["settings"]["cover_image"][0]["path"],
            format!("uploads/{cover}")
        );
        let chapters = json["views"]["contents"]["children"].as_array().unwrap();
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0]["title"], "One");
        assert_eq!(chapters[0]["published"]["year"], 2026);
        assert!(
            chapters[0]["content"]["blocks"][0]["html"]
                .as_str()
                .unwrap()
                .contains("First text")
        );
        assert_eq!(chapters[0]["content"]["endnotes"], json!([]));
        assert_eq!(chapters[0]["children"][0]["title"], "One.A");
        assert_eq!(chapters[0]["sub"], json!({}));
        // persons of all sections are aggregated per field
        assert_eq!(
            json["aggregated"]["authors"],
            json!([
                {"NameString": "Author of One"},
                {"NameString": "Author of One.A"},
                {"NameString": "Author of Two"},
                {"NameString": "Zed Zulu"}
            ])
        );
        assert_eq!(json["warnings"], json!([]));

        // the filter applies to the children of the root sections
        let second = sections[1].id.unwrap();
        let filter = [second];
        let prepared = prepare_project(project(), &ctx(Some(&filter))).await;
        let json = serde_json::to_value(&prepared).unwrap();
        let chapters = json["views"]["contents"]["children"].as_array().unwrap();
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0]["title"], "Two");
        assert_eq!(json["views"]["metadata"]["title"], "Book");
        Ok(())
    }
}
