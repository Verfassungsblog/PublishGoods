//! Prepares the content of a v2 project ([`ProjectViews`] of a [`TemplateLayout`]) as context
//! of the Handlebars templates ([`PreparedProjectV2`], see there for its shape).
//!
//! Settings are found through the layout, not by field name: the CSL style is the first
//! `csl_style` field with a value in the root sections, the citation language the
//! `CitationLanguage` role (else the `Language` role of the root sections), soft hyphens the
//! `SoftHyphens` role. Sections and values that don't fit the layout are left out.

use crate::db::repositories::persons;
use crate::export::preprocessing::{
    get_hyphenation_dict, hyphenate_text, render_citations_with, render_content_block,
    unescape_html,
};
use crate::storage::project_storage::current::{Bibliography, PersonUuidOrString};
use crate::storage::project_storage::sections::content::current::decode_yjs_content;
use crate::templates_editor::template::{
    ChoiceValue, Field, FieldRole, FieldType, FieldValue, FieldValues, ProjectViews, Section,
    SelectOption, TemplateLayout,
};
use crate::templates_editor::values::{self, Placement};
use crate::utils::csl::CslData;
use async_recursion::async_recursion;
use hyphenation::{Load, Standard};
use language::Language;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use vb_exchange::projects::{
    DetailedDate, Person, PersonOrString, PreparedChoice, PreparedContent, PreparedDateTime,
    PreparedEndnote, PreparedFile, PreparedProjectInfo, PreparedProjectV2, PreparedSectionV2,
    PreparedValue, PreparedValues,
};

/// Where the binary states of the yrs documents of block editors come from
pub enum DocSource {
    /// Files at `<data_path>/sections/<doc id>`, for projects in the database
    Files { data_path: String },
    /// In memory, for projects that only exist in memory (external rendering jobs)
    Memory(HashMap<Uuid, Vec<u8>>),
}

impl DocSource {
    async fn read(&self, id: Uuid) -> Vec<u8> {
        match self {
            DocSource::Files { data_path } => tokio::fs::read(
                PathBuf::from(data_path)
                    .join("sections")
                    .join(id.to_string()),
            )
            .await
            .unwrap_or_default(),
            DocSource::Memory(docs) => docs.get(&id).cloned().unwrap_or_default(),
        }
    }
}

/// A v2 project to export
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

/// Project-wide settings found through the layout
struct Settings {
    citations: HashMap<String, String>,
    soft_hyphens: bool,
    /// Language of the root sections, for hyphenation of sections without language
    language: Option<Language>,
}

struct Preparer<'a> {
    ctx: &'a PrepareContext<'a>,
    layout: &'a TemplateLayout,
    settings: Settings,
    warnings: Vec<String>,
    /// Persons of every persons field by field name, in order of appearance
    aggregated: HashMap<String, Vec<PersonOrString>>,
    /// Hyphenation dictionaries by language tag
    dicts: HashMap<Option<String>, Standard>,
}

pub async fn prepare_project_v2(
    project: ExportProject,
    ctx: &PrepareContext<'_>,
) -> PreparedProjectV2 {
    let layout = &project.layout;
    let roots: Vec<&Section> = layout
        .root_views
        .iter()
        .filter_map(|name| project.views.0.get(name))
        .filter(|section| {
            !values::orphaned(
                layout,
                &section.view,
                Placement::Root {
                    slot: &section.view,
                },
            )
        })
        .collect();

    let csl_style = roots.iter().find_map(|section| {
        let view = layout.view(&section.view)?;
        let values = values::compatible_values(&view.fields, &section.values);
        first_of_type(
            &view.fields,
            &values,
            &|field_type, value| match (field_type, value) {
                (FieldType::CslStyle, FieldValue::CslStyle(style)) if !style.is_empty() => {
                    Some(style.clone())
                }
                _ => None,
            },
        )
    });
    let root_role = |role| {
        roots
            .iter()
            .find_map(|section| role_value(layout, section, role).cloned())
    };
    let language = match root_role(FieldRole::Language) {
        Some(FieldValue::Languages(languages)) => languages.first().copied(),
        _ => None,
    };
    let citation_language = match root_role(FieldRole::CitationLanguage) {
        Some(FieldValue::Languages(languages)) => languages.first().copied(),
        _ => None,
    }
    .or(language);
    let soft_hyphens = matches!(
        root_role(FieldRole::SoftHyphens),
        Some(FieldValue::Bool(true))
    );

    let citations = render_citations_with(
        &project.bibliography,
        csl_style.as_deref(),
        citation_language.map(|l| l.as_tag()).as_deref(),
        ctx.csl_data,
    );

    let mut preparer = Preparer {
        ctx,
        layout,
        settings: Settings {
            citations,
            soft_hyphens,
            language,
        },
        warnings: vec![],
        aggregated: HashMap::new(),
        dicts: HashMap::new(),
    };

    let mut views = HashMap::new();
    for root in roots {
        let mut root = root.clone();
        if let Some(filter) = ctx.filter {
            root.children.retain(|child| filter.contains(&child.id));
        }
        let prepared = preparer.section(&root, None).await;
        views.insert(root.view.clone(), prepared);
    }

    let mut aggregated = preparer.aggregated;
    for persons in aggregated.values_mut() {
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

/// The value of the field with `role` in the section (or its sub sections), if it fits the field
fn role_value<'s>(
    layout: &TemplateLayout,
    section: &'s Section,
    role: FieldRole,
) -> Option<&'s FieldValue> {
    values::role_field(layout, &section.view, role)?.get(section)
}

/// The first value in `fields` (recursively in groups) for which `pick` returns something
fn first_of_type<T>(
    fields: &[Field],
    values: &FieldValues,
    pick: &dyn Fn(&FieldType, &FieldValue) -> Option<T>,
) -> Option<T> {
    fields.iter().find_map(|field| {
        let value = values.0.get(&field.name)?;
        match (&field.field_type, value) {
            (FieldType::FieldGroup { fields }, FieldValue::Group(values)) => {
                first_of_type(fields, values, pick)
            }
            (field_type, value) => pick(field_type, value),
        }
    })
}

impl Preparer<'_> {
    /// `language` is the language of the nearest ancestor that has one
    #[async_recursion]
    async fn section(
        &mut self,
        section: &Section,
        language: Option<Language>,
    ) -> PreparedSectionV2 {
        let layout = self.layout;
        let view = layout
            .view(&section.view)
            .expect("only sections of known views are prepared");
        let language = match role_value(layout, section, FieldRole::Language) {
            Some(FieldValue::Languages(languages)) if !languages.is_empty() => Some(languages[0]),
            _ => language.or(self.settings.language),
        };

        // only this section, its sub sections and children report their own
        let own = Section {
            sub_sections: HashMap::new(),
            children: vec![],
            ..section.clone()
        };
        for missing in values::missing_required(layout, &own) {
            let title = crate::projects::api::views::section_title(layout, section);
            self.warnings.push(format!(
                "`{title}` ({}): the required field `{}` has no value",
                missing.view, missing.field
            ));
        }

        let values = values::compatible_values(&view.fields, &section.values);
        let hyphenate: Vec<String> = [FieldRole::Title, FieldRole::Subtitle]
            .into_iter()
            .filter(|_| self.settings.soft_hyphens)
            .filter_map(|role| {
                let field = values::role_field(layout, &section.view, role)?;
                (field.sub_path.is_empty() && field.field_path.len() == 1)
                    .then(|| field.field_path[0].clone())
            })
            .collect();
        let mut prepared = self.values(&view.fields, &values, language).await;
        for name in hyphenate {
            if let Some(PreparedValue::Text(text)) = prepared.get_mut(&name) {
                let dict = self.dict(language);
                *text = hyphenate_text(std::mem::take(text), dict);
            }
        }

        let mut sub = HashMap::new();
        for name in &view.sub_views {
            if let Some(sub_section) = section.sub_sections.get(name)
                && sub_section.view == *name
            {
                sub.insert(name.clone(), self.section(sub_section, language).await);
            }
        }
        let mut children = vec![];
        for child in &section.children {
            if view.addable_views.contains(&child.view) && layout.view(&child.view).is_some() {
                children.push(self.section(child, language).await);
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

    fn dict(&mut self, language: Option<Language>) -> &Standard {
        let key = language.map(|language| language.as_tag().to_string());
        self.dicts.entry(key).or_insert_with(|| {
            language
                .as_ref()
                .and_then(get_hyphenation_dict)
                .unwrap_or_else(|| {
                    Standard::from_embedded(hyphenation::Language::EnglishUS)
                        .expect("embedded dictionary")
                })
        })
    }

    /// Prepares values that fit `fields` (see `values::compatible_values`)
    #[async_recursion]
    async fn values(
        &mut self,
        fields: &[Field],
        values: &FieldValues,
        language: Option<Language>,
    ) -> PreparedValues {
        let mut prepared = PreparedValues::new();
        for field in fields {
            let Some(value) = values.0.get(&field.name) else {
                continue;
            };
            if let Some(value) = self.value(field, value, language).await {
                prepared.insert(field.name.clone(), value);
            }
        }
        prepared
    }

    async fn value(
        &mut self,
        field: &Field,
        value: &FieldValue,
        language: Option<Language>,
    ) -> Option<PreparedValue> {
        Some(match value {
            FieldValue::Text(text) | FieldValue::CslStyle(text) | FieldValue::Ddc(text) => {
                PreparedValue::Text(text.clone())
            }
            FieldValue::Int(int) => PreparedValue::Int(*int),
            FieldValue::Float(float) => PreparedValue::Float(*float),
            FieldValue::Bool(bool) => PreparedValue::Bool(*bool),
            FieldValue::Date(date) => PreparedValue::Date(DetailedDate::from(*date)),
            FieldValue::DateTime(date_time) => PreparedValue::DateTime(PreparedDateTime {
                date: DetailedDate::from(date_time.date()),
                time: date_time.format("%H:%M").to_string(),
                iso: date_time.format("%Y-%m-%dT%H:%M:%S").to_string(),
            }),
            FieldValue::Time(time) => PreparedValue::Text(time.format("%H:%M:%S").to_string()),
            FieldValue::Choice(choice) => PreparedValue::Choice(prepared_choice(field, choice)),
            FieldValue::Choices(choices) => PreparedValue::Choices(
                choices
                    .iter()
                    .map(|choice| prepared_choice(field, choice))
                    .collect(),
            ),
            FieldValue::Yrs(id) => PreparedValue::Content(self.content(*id, language).await),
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
                let FieldType::FieldGroup { fields } = &field.field_type else {
                    return None;
                };
                PreparedValue::Group(self.values(fields, values, language).await)
            }
            FieldValue::List(rows) => {
                let FieldType::List { fields, .. } = &field.field_type else {
                    return None;
                };
                let mut prepared = Vec::with_capacity(rows.len());
                for row in rows {
                    prepared.push(self.values(fields, row, language).await);
                }
                PreparedValue::List(prepared)
            }
            FieldValue::Persons(links) => {
                let persons = self.persons(links).await;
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

    async fn persons(&mut self, links: &[PersonUuidOrString]) -> Vec<PersonOrString> {
        let mut persons = Vec::with_capacity(links.len());
        for link in links {
            match link {
                PersonUuidOrString::PersonUuid(id) => {
                    let person = match self.ctx.in_memory_persons.get(id) {
                        Some(person) => Ok(person.clone()),
                        None => persons::get(self.ctx.pool, *id).await,
                    };
                    match person {
                        Ok(person) => persons.push(PersonOrString::Person(person.into())),
                        Err(e) => self
                            .warnings
                            .push(format!("The person {id} couldn't be loaded: {e}")),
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
    async fn content(&mut self, id: Uuid, language: Option<Language>) -> PreparedContent {
        let state = self.ctx.docs.read(id).await;
        let blocks = decode_yjs_content(&state).unwrap_or_default();
        let soft_hyphens = self.settings.soft_hyphens;
        let uploads_dir = self.ctx.uploads_dir;
        // the dictionary is borrowed from `self`, the citations too
        self.dict(language);
        let dict = &self.dicts[&language.map(|language| language.as_tag().to_string())];
        let mut endnote_storage: Vec<(Uuid, String)> = vec![];
        let mut prepared_blocks = Vec::with_capacity(blocks.len());
        for block in blocks {
            prepared_blocks.push(
                render_content_block(
                    block,
                    &mut endnote_storage,
                    dict,
                    &self.settings.citations,
                    uploads_dir,
                    soft_hyphens,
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
            add_soft_hyphens: false,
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
        let prepared = prepare_project_v2(project(), &ctx(None)).await;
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
        let prepared = prepare_project_v2(project(), &ctx(Some(&filter))).await;
        let json = serde_json::to_value(&prepared).unwrap();
        let chapters = json["views"]["contents"]["children"].as_array().unwrap();
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0]["title"], "Two");
        assert_eq!(json["views"]["metadata"]["title"], "Book");
        Ok(())
    }
}
