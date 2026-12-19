//! Puts imported sections into the layout of the target project: the imported data is stored in
//! the fields with the matching roles (see [`FieldRole`]), what the layout has no role for is
//! dropped and logged.

use crate::import::processing::ImportError;
use crate::storage::project_storage::sections::Section as OldSection;
use crate::templates_editor::template::{
    ChoiceValue, FieldRole, FieldType, FieldValue, ProjectViews, Section, TemplateLayout,
};
use crate::templates_editor::values;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use uuid::Uuid;
use vb_exchange::projects::{IdentifierType, Keyword};

/// Where imported sections are added: as children of `parent_id`, as instances of `view`
#[derive(Debug, Clone, PartialEq)]
pub struct ImportTarget {
    pub parent_id: Uuid,
    pub view: String,
}

/// The first of the `addable_views` of `parent_view` that has a field with the `Content` role
fn content_view<'a>(layout: &'a TemplateLayout, parent_view: &str) -> Option<&'a str> {
    layout
        .view(parent_view)?
        .addable_views
        .iter()
        .find_map(|name| {
            values::role_field(layout, name, FieldRole::Content).map(|_| name.as_str())
        })
}

/// Where to import into: below `parent` (its id and view) if given, else below the first root
/// section that may contain a view with a `Content` role.
pub fn import_target(
    layout: &TemplateLayout,
    tree: &ProjectViews,
    parent: Option<(Uuid, &str)>,
) -> Result<ImportTarget, ImportError> {
    if let Some((parent_id, parent_view)) = parent {
        let view = content_view(layout, parent_view).ok_or(ImportError::NoImportTarget)?;
        return Ok(ImportTarget {
            parent_id,
            view: view.to_string(),
        });
    }
    layout
        .root_views
        .iter()
        .find_map(|root| {
            let view = content_view(layout, root)?;
            Some(ImportTarget {
                parent_id: tree.0.get(root)?.id,
                view: view.to_string(),
            })
        })
        .ok_or(ImportError::NoImportTarget)
}

/// An imported section in the layout of its project
#[derive(Debug)]
pub struct ImportedV2 {
    pub section: Section,
    /// Binary yrs states of the section's documents (its content), by document id
    pub docs: HashMap<Uuid, Vec<u8>>,
    /// Imported data the layout has no field for, for the import log
    pub dropped: Vec<String>,
}

/// Creates a section of `view` from an imported section, setting every value through its role.
/// Sub sections of the import become children if `view` may contain itself, else they are dropped.
pub fn import_into(layout: &TemplateLayout, view: &str, imported: &OldSection) -> ImportedV2 {
    let mut section = values::instantiate(layout, view).expect("the target view exists");
    let mut docs = HashMap::new();
    let mut dropped = vec![];
    let metadata = &imported.metadata;

    let mut set =
        |role: FieldRole, value: Option<FieldValue>, what: &str, dropped: &mut Vec<String>| {
            let Some(value) = value else { return };
            let stored = values::role_field(layout, view, role)
                .and_then(|field| field.set(&mut section, fit(&field.field.field_type, value)?));
            if stored.is_none() {
                dropped.push(what.to_string());
            }
        };
    let text =
        |value: &str| (!value.trim().is_empty()).then(|| FieldValue::Text(value.to_string()));

    set(
        FieldRole::Title,
        text(&metadata.title),
        "title",
        &mut dropped,
    );
    set(
        FieldRole::Subtitle,
        metadata.subtitle.as_deref().and_then(text),
        "subtitle",
        &mut dropped,
    );
    set(
        FieldRole::Authors,
        (!metadata.authors.is_empty()).then(|| FieldValue::Persons(metadata.authors.clone())),
        "authors",
        &mut dropped,
    );
    if !metadata.editors.is_empty() {
        dropped.push("editors".to_string());
    }
    set(
        FieldRole::WebUrl,
        metadata.web_url.as_deref().and_then(text),
        "link",
        &mut dropped,
    );
    let doi = metadata
        .identifiers
        .iter()
        .find(|identifier| identifier.identifier_type == IdentifierType::DOI)
        .map(|identifier| identifier.value.as_str());
    set(FieldRole::Doi, doi.and_then(text), "doi", &mut dropped);
    set(
        FieldRole::Published,
        metadata.published.map(FieldValue::Date),
        "date",
        &mut dropped,
    );
    set(
        FieldRole::LastModified,
        metadata.last_changed.map(FieldValue::DateTime),
        "modified",
        &mut dropped,
    );
    set(
        FieldRole::Language,
        metadata
            .lang
            .map(|language| FieldValue::Languages(vec![language])),
        "language",
        &mut dropped,
    );

    let mut custom_fields = metadata.custom_fields.clone();
    if let Some(JsonValue::String(slug)) = custom_fields.remove("wp_slug") {
        set(FieldRole::WpSlug, text(&slug), "wp_slug", &mut dropped);
    }
    // the names if they could be resolved, else the ids
    let resolved = custom_fields.remove("wp_tags_resolved");
    let tags = custom_fields.remove("wp_tags");
    let tags: Vec<String> = resolved
        .or(tags)
        .and_then(|tags| match tags {
            JsonValue::Array(tags) => Some(tags),
            _ => None,
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|tag| match tag {
            JsonValue::String(tag) => Some(tag),
            JsonValue::Number(id) => Some(id.to_string()),
            _ => None,
        })
        .collect();
    if !tags.is_empty() {
        set(
            FieldRole::WpTags,
            Some(FieldValue::GndTags(
                tags.into_iter()
                    .map(|title| Keyword { title, gnd: None })
                    .collect(),
            )),
            "wp_tags",
            &mut dropped,
        );
    }
    if let Some(JsonValue::Object(mut acf)) = custom_fields.remove("wp_acf") {
        if let Some(JsonValue::String(copyright)) = acf.remove("copyright") {
            set(
                FieldRole::Copyright,
                text(&copyright),
                "copyright",
                &mut dropped,
            );
        }
        // already imported as subtitle and DOI
        acf.remove("subheadline");
        acf.remove("doi");
        for (key, value) in acf {
            let empty = matches!(value, JsonValue::Null | JsonValue::Bool(false))
                || value.as_str() == Some("");
            if !empty {
                dropped.push(format!("wp_acf.{key}"));
            }
        }
    }
    let mut keys: Vec<String> = custom_fields.into_keys().collect();
    keys.sort();
    dropped.extend(keys);

    match values::role_field(layout, view, FieldRole::Content).and_then(|field| field.get(&section))
    {
        Some(FieldValue::Yrs(doc)) => {
            docs.insert(*doc, imported.content.clone());
        }
        _ if !imported.content.is_empty() => dropped.push("content".to_string()),
        _ => {}
    }

    let nests = layout
        .view(view)
        .is_some_and(|v| v.addable_views.iter().any(|name| name == view));
    for sub_section in &imported.sub_sections {
        if nests {
            let child = import_into(layout, view, sub_section);
            docs.extend(child.docs);
            dropped.extend(child.dropped);
            section.children.push(child.section);
        } else {
            dropped.push(format!("sub section `{}`", sub_section.metadata.title));
        }
    }
    dropped.dedup();

    ImportedV2 {
        section,
        docs,
        dropped,
    }
}

/// Converts `value` to the variant `field_type` holds, `None` if it can't hold it
fn fit(field_type: &FieldType, value: FieldValue) -> Option<FieldValue> {
    let value = match (field_type, value) {
        (FieldType::DateTime, FieldValue::Date(date)) => {
            FieldValue::DateTime(date.and_hms_opt(0, 0, 0)?)
        }
        (FieldType::Date, FieldValue::DateTime(date_time)) => FieldValue::Date(date_time.date()),
        (FieldType::Select { multiple: true, .. }, FieldValue::GndTags(tags)) => {
            FieldValue::Choices(
                tags.into_iter()
                    .map(|tag| ChoiceValue::Other { text: tag.title })
                    .collect(),
            )
        }
        (FieldType::LanguageSelect { multiple: false }, FieldValue::Languages(mut languages)) => {
            languages.truncate(1);
            FieldValue::Languages(languages)
        }
        (_, value) => value,
    };
    values::fits(field_type, &value).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::project_storage::current::PersonUuidOrString;
    use crate::storage::project_storage::sections::SectionMetadata;
    use crate::templates_editor::legacy_template::*;
    use serde_json::json;
    use vb_exchange::projects::Identifier;

    fn wordpress_post() -> OldSection {
        OldSection {
            id: Some(Uuid::new_v4()),
            css_classes: vec![],
            sub_sections: vec![],
            content: vec![1, 2, 3],
            visible_in_toc: true,
            metadata: SectionMetadata {
                title: "Post".to_string(),
                toc_title_subtitle_override: None,
                subtitle: Some("Sub".to_string()),
                authors: vec![PersonUuidOrString::NameString("Ada".to_string())],
                editors: vec![],
                web_url: Some("https://example.org/post".to_string()),
                identifiers: vec![Identifier {
                    id: None,
                    name: "DOI".to_string(),
                    value: "10.1/x".to_string(),
                    identifier_type: IdentifierType::DOI,
                }],
                published: chrono::NaiveDate::from_ymd_opt(2026, 1, 2),
                last_changed: chrono::NaiveDate::from_ymd_opt(2026, 1, 3)
                    .unwrap()
                    .and_hms_opt(4, 5, 6),
                lang: language::Language::from_tag("de-DE"),
                custom_fields: serde_json::from_value(json!({
                    "wp_slug": "post",
                    "wp_tags": [3, 7],
                    "wp_tags_resolved": ["Law", "Courts"],
                    "wp_categories": [1],
                    "wp_acf": {"doi": "10.1/x", "copyright": "CC", "subheadline": "Sub", "image": false, "teaser": "t"}
                }))
                .unwrap(),
            },
        }
    }

    #[test]
    fn imports_wordpress_metadata_through_roles() {
        let layout = legacy_layout();
        let imported = import_into(&layout, SECTION_VIEW, &wordpress_post());
        let values = &imported.section.values.0;
        let text = |s: &str| FieldValue::Text(s.to_string());
        assert_eq!(values[TITLE], text("Post"));
        assert_eq!(values[SUBTITLE], text("Sub"));
        assert_eq!(values[WEB_URL], text("https://example.org/post"));
        assert_eq!(values[DOI], text("10.1/x"));
        assert_eq!(values[COPYRIGHT], text("CC"));
        assert_eq!(values[WP_SLUG], text("post"));
        assert!(matches!(&values[WP_TAGS], FieldValue::GndTags(tags) if tags[0].title == "Law"));
        assert!(matches!(values[PUBLISHED], FieldValue::Date(_)));
        assert!(matches!(values[LAST_CHANGED], FieldValue::DateTime(_)));
        assert!(matches!(&values[LANGUAGE], FieldValue::Languages(l) if l.len() == 1));
        let FieldValue::Yrs(doc) = values[CONTENT] else {
            panic!("content document expected")
        };
        assert_eq!(imported.docs[&doc], vec![1, 2, 3]);
        assert_eq!(imported.dropped, vec!["wp_acf.teaser", "wp_categories"]);
    }

    #[test]
    fn values_without_role_are_dropped() {
        let layout: TemplateLayout = serde_json::from_value(json!({
            "root_views": ["blog"],
            "views": [
                {"name": "blog", "addable_views": ["post"]},
                {"name": "post", "fields": [
                    {"name": "headline", "type": "text", "role": "title"},
                    {"name": "when", "type": "date_time", "role": "published"},
                    {"name": "tags", "type": "select", "options": [], "allow_other": true, "multiple": true, "role": "wp_tags"},
                    {"name": "body", "type": "block_editor", "role": "content"}
                ]}
            ]
        }))
        .unwrap();
        let tree = ProjectViews(HashMap::from([(
            "blog".to_string(),
            values::instantiate(&layout, "blog").unwrap(),
        )]));
        let target = import_target(&layout, &tree, None).unwrap();
        assert_eq!(target.view, "post");
        assert_eq!(target.parent_id, tree.0["blog"].id);

        let imported = import_into(&layout, "post", &wordpress_post());
        let values = &imported.section.values.0;
        assert_eq!(values["headline"], FieldValue::Text("Post".to_string()));
        assert!(matches!(values["when"], FieldValue::DateTime(_)));
        assert!(matches!(&values["tags"], FieldValue::Choices(tags) if tags.len() == 2));
        for dropped in [
            "subtitle",
            "authors",
            "link",
            "doi",
            "modified",
            "language",
            "wp_slug",
            "copyright",
        ] {
            assert!(imported.dropped.contains(&dropped.to_string()), "{dropped}");
        }
    }

    #[test]
    fn layouts_without_content_role_have_no_target() {
        let layout: TemplateLayout = serde_json::from_value(json!({
            "root_views": ["meta"],
            "views": [{"name": "meta", "fields": [{"name": "title", "type": "text"}]}]
        }))
        .unwrap();
        assert!(matches!(
            import_target(&layout, &ProjectViews::default(), None),
            Err(ImportError::NoImportTarget)
        ));
    }
}
