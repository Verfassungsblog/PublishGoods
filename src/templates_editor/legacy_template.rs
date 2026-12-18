//! The v2 layout of the templates from before v2: every old template implies the same fixed
//! project metadata, settings and section tree, see [`legacy_layout`]. Used by
//! [`crate::db::template_v2_migration`] to migrate the old templates and projects.

use crate::templates_editor::template::{
    Field, FieldRole, FieldType, SelectOption, TemplateLayout, UploadKind, View,
};

/// Root view with the project metadata (`projects` columns + `persons_projects`)
pub const METADATA_VIEW: &str = "metadata";
/// Root view with the project settings (`projects` columns)
pub const SETTINGS_VIEW: &str = "settings";
/// Root view holding the top level sections as `children`
pub const CONTENTS_VIEW: &str = "contents";
/// A section of the old section tree, its sub sections are its `children`
pub const SECTION_VIEW: &str = "section";

pub const TITLE: &str = "title";
pub const SUBTITLE: &str = "subtitle";
pub const AUTHORS: &str = "authors";
pub const EDITORS: &str = "editors";
pub const WEB_URL: &str = "web_url";
pub const IDENTIFIERS: &str = "identifiers";
pub const PUBLISHED: &str = "published";
pub const CUSTOM_FIELDS: &str = "custom_fields";

pub const LANGUAGES: &str = "languages";
pub const NUMBER_OF_PAGES: &str = "number_of_pages";
pub const SHORT_ABSTRACT: &str = "short_abstract";
pub const LONG_ABSTRACT: &str = "long_abstract";
pub const KEYWORDS: &str = "keywords";
pub const DDC: &str = "ddc";
pub const LICENSE: &str = "license";
pub const SERIES: &str = "series";
pub const VOLUME: &str = "volume";
pub const EDITION: &str = "edition";
pub const PUBLISHER: &str = "publisher";

pub const TOC_ENABLED: &str = "toc_enabled";
pub const CSL_STYLE: &str = "csl_style";
pub const CSL_LANGUAGE: &str = "csl_language";
pub const COVER_IMAGE: &str = "cover_image";
pub const BACKCOVER_IMAGE: &str = "backcover_image";
pub const ADD_SOFT_HYPHENS: &str = "add_soft_hyphens";

pub const TOC_TITLE_SUBTITLE_OVERRIDE: &str = "toc_title_subtitle_override";
pub const LANGUAGE: &str = "language";
pub const VISIBLE_IN_TOC: &str = "visible_in_toc";
pub const CSS_CLASSES: &str = "css_classes";
pub const DOI: &str = "doi";
pub const COPYRIGHT: &str = "copyright";
pub const WP_SLUG: &str = "wp_slug";
pub const WP_TAGS: &str = "wp_tags";
pub const LAST_CHANGED: &str = "last_changed";
pub const CONTENT: &str = "content";

/// Fields of an `identifiers` row. `id` is the id the identifier had in the database.
pub const IDENTIFIER_ID: &str = "id";
pub const IDENTIFIER_NAME: &str = "name";
pub const IDENTIFIER_TYPE: &str = "type";
pub const IDENTIFIER_VALUE: &str = "value";
/// Field of a `css_classes` row
pub const CSS_CLASS: &str = "class";
/// Fields of a `custom_fields` row
pub const CUSTOM_FIELD_KEY: &str = "key";
pub const CUSTOM_FIELD_VALUE: &str = "value";

/// Options of the `type` of an identifier, the snake_case names of
/// [`vb_exchange::projects::IdentifierType`] (`Other` is stored as free text)
pub const IDENTIFIER_TYPES: [&str; 8] =
    ["doi", "isbn", "issn", "url", "urn", "orcid", "ror", "gnd"];
/// Options of the `license`, the snake_case names of [`vb_exchange::projects::License`] (`Other`
/// is stored as free text)
pub const LICENSES: [&str; 7] = [
    "cc0",
    "cc_by_4",
    "cc_by_sa_4",
    "cc_by_nd_4",
    "cc_by_nc_4",
    "cc_by_nc_sa_4",
    "cc_by_nc_nd_4",
];

fn field(name: &str, label: &str, field_type: FieldType) -> Field {
    Field {
        name: name.to_string(),
        label: Some(label.to_string()),
        description: None,
        required: false,
        width: None,
        role: None,
        field_type,
    }
}

fn with_role(mut field: Field, role: FieldRole) -> Field {
    field.role = Some(role);
    field
}

fn text(name: &str, label: &str) -> Field {
    field(
        name,
        label,
        FieldType::Text {
            html: false,
            lines: 1,
        },
    )
}

fn html(name: &str, label: &str, lines: usize) -> Field {
    field(name, label, FieldType::Text { html: true, lines })
}

fn persons(name: &str, label: &str) -> Field {
    field(name, label, FieldType::Persons { multiple: true })
}

fn options(names: &[&str]) -> Vec<SelectOption> {
    names
        .iter()
        .map(|name| SelectOption {
            name: name.to_string(),
            label: None,
            description: None,
        })
        .collect()
}

fn identifiers() -> Field {
    field(
        IDENTIFIERS,
        "Identifiers",
        FieldType::List {
            fields: vec![
                text(IDENTIFIER_ID, "Id"),
                text(IDENTIFIER_NAME, "Name"),
                field(
                    IDENTIFIER_TYPE,
                    "Type",
                    FieldType::Select {
                        options: options(&IDENTIFIER_TYPES),
                        allow_other: true,
                        multiple: false,
                    },
                ),
                text(IDENTIFIER_VALUE, "Value"),
            ],
            min_rows: None,
            max_rows: None,
        },
    )
}

fn custom_fields() -> Field {
    field(
        CUSTOM_FIELDS,
        "Custom fields",
        FieldType::List {
            fields: vec![
                text(CUSTOM_FIELD_KEY, "Key"),
                field(
                    CUSTOM_FIELD_VALUE,
                    "Value",
                    FieldType::Text {
                        html: false,
                        lines: 3,
                    },
                ),
            ],
            min_rows: None,
            max_rows: None,
        },
    )
}

fn upload(name: &str, label: &str) -> Field {
    field(
        name,
        label,
        FieldType::Upload {
            kind: UploadKind::Image,
            multiple: false,
        },
    )
}

fn view(name: &str, label: &str, fields: Vec<Field>, addable_views: &[&str]) -> View {
    View {
        name: name.to_string(),
        label: Some(label.to_string()),
        description: None,
        fields,
        sub_views: vec![],
        addable_views: addable_views.iter().map(|view| view.to_string()).collect(),
    }
}

/// The layout every template had before v2. Field names are the `pub const`s of this module.
/// No field is `required`, as the old data has empty titles etc.
pub fn legacy_layout() -> TemplateLayout {
    let title = with_role(text(TITLE, "Title"), FieldRole::Title);

    let metadata = view(
        METADATA_VIEW,
        "Metadata",
        vec![
            title.clone(),
            with_role(text(SUBTITLE, "Subtitle"), FieldRole::Subtitle),
            with_role(persons(AUTHORS, "Authors"), FieldRole::Authors),
            persons(EDITORS, "Editors"),
            with_role(field(WEB_URL, "Web URL", FieldType::Url), FieldRole::WebUrl),
            identifiers(),
            with_role(
                field(PUBLISHED, "Published", FieldType::Date),
                FieldRole::Published,
            ),
            with_role(
                field(
                    LANGUAGES,
                    "Languages",
                    FieldType::LanguageSelect { multiple: true },
                ),
                FieldRole::Language,
            ),
            field(
                NUMBER_OF_PAGES,
                "Number of pages",
                FieldType::Number {
                    floating: false,
                    min: Some(0.0),
                    max: None,
                    step: None,
                    slider: false,
                },
            ),
            html(SHORT_ABSTRACT, "Short abstract", 3),
            html(LONG_ABSTRACT, "Long abstract", 8),
            field(
                KEYWORDS,
                "Keywords",
                FieldType::GndTag {
                    multiple: true,
                    allow_non_gnd: true,
                    entity_types: vec![],
                },
            ),
            field(DDC, "DDC", FieldType::Ddc),
            field(
                LICENSE,
                "License",
                FieldType::Select {
                    options: options(&LICENSES),
                    allow_other: true,
                    multiple: false,
                },
            ),
            text(SERIES, "Series"),
            text(VOLUME, "Volume"),
            text(EDITION, "Edition"),
            text(PUBLISHER, "Publisher"),
            custom_fields(),
        ],
        &[],
    );

    let settings = view(
        SETTINGS_VIEW,
        "Settings",
        vec![
            field(TOC_ENABLED, "Table of contents", FieldType::Checkbox),
            field(CSL_STYLE, "Citation style", FieldType::CslStyle),
            with_role(
                field(
                    CSL_LANGUAGE,
                    "Citation language",
                    FieldType::LanguageSelect { multiple: false },
                ),
                FieldRole::CitationLanguage,
            ),
            upload(COVER_IMAGE, "Cover image"),
            upload(BACKCOVER_IMAGE, "Back cover image"),
            with_role(
                field(ADD_SOFT_HYPHENS, "Add soft hyphens", FieldType::Checkbox),
                FieldRole::SoftHyphens,
            ),
        ],
        &[],
    );

    let contents = view(CONTENTS_VIEW, "Contents", vec![], &[SECTION_VIEW]);

    let section = view(
        SECTION_VIEW,
        "Section",
        vec![
            title,
            text(
                TOC_TITLE_SUBTITLE_OVERRIDE,
                "Table of contents title override",
            ),
            with_role(text(SUBTITLE, "Subtitle"), FieldRole::Subtitle),
            with_role(persons(AUTHORS, "Authors"), FieldRole::Authors),
            persons(EDITORS, "Editors"),
            with_role(field(WEB_URL, "Web URL", FieldType::Url), FieldRole::WebUrl),
            identifiers(),
            with_role(
                field(PUBLISHED, "Published", FieldType::Date),
                FieldRole::Published,
            ),
            with_role(
                field(LAST_CHANGED, "Last changed", FieldType::DateTime),
                FieldRole::LastModified,
            ),
            with_role(
                field(
                    LANGUAGE,
                    "Language",
                    FieldType::LanguageSelect { multiple: false },
                ),
                FieldRole::Language,
            ),
            field(
                VISIBLE_IN_TOC,
                "Visible in table of contents",
                FieldType::Checkbox,
            ),
            field(
                CSS_CLASSES,
                "CSS classes",
                FieldType::List {
                    fields: vec![text(CSS_CLASS, "Class")],
                    min_rows: None,
                    max_rows: None,
                },
            ),
            with_role(text(DOI, "DOI"), FieldRole::Doi),
            with_role(text(COPYRIGHT, "Copyright"), FieldRole::Copyright),
            with_role(text(WP_SLUG, "WordPress slug"), FieldRole::WpSlug),
            with_role(
                field(
                    WP_TAGS,
                    "WordPress tags",
                    FieldType::GndTag {
                        multiple: true,
                        allow_non_gnd: true,
                        entity_types: vec![],
                    },
                ),
                FieldRole::WpTags,
            ),
            custom_fields(),
            with_role(
                field(CONTENT, "Content", FieldType::BlockEditor),
                FieldRole::Content,
            ),
        ],
        &[SECTION_VIEW],
    );

    TemplateLayout {
        root_views: vec![
            METADATA_VIEW.to_string(),
            SETTINGS_VIEW.to_string(),
            CONTENTS_VIEW.to_string(),
        ],
        views: vec![metadata, settings, contents, section],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates_editor::template::TemplateData;
    use std::collections::HashMap;

    fn template() -> TemplateData {
        TemplateData {
            name: "legacy".to_string(),
            description: String::new(),
            export_formats: HashMap::new(),
            layout: legacy_layout(),
        }
    }

    #[test]
    fn legacy_layout_is_valid() {
        assert_eq!(template().validate(), Ok(()));
    }

    #[test]
    fn legacy_layout_survives_serde() {
        let json = serde_json::to_value(template()).unwrap();
        let parsed: TemplateData = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), json);
        assert_eq!(
            parsed_root_views(&json),
            ["metadata", "settings", "contents"]
        );
    }

    fn parsed_root_views(json: &serde_json::Value) -> Vec<&str> {
        json["root_views"]
            .as_array()
            .unwrap()
            .iter()
            .map(|view| view.as_str().unwrap())
            .collect()
    }
}
