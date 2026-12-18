//! Values of the sections of a v2 project: validation of values sent by clients, filtering of
//! values that don't fit the current layout, and creating / completing the section tree of a
//! [`TemplateLayout`].
//!
//! Compatibility rule: a value whose variant doesn't fit the type of its field, or whose field no
//! longer exists (e.g. after switching the template or editing the layout), stays in the database
//! but is ignored by the editor and the export, see [`compatible_values`]. Switching back to the
//! old layout restores it.

use crate::storage::project_storage::current::PersonUuidOrString;
use crate::templates_editor::template::{
    ChoiceValue, Field, FieldRole, FieldType, FieldValue, FieldValues, ProjectViews, Section,
    SelectOption, TemplateLayout, View,
};
use std::collections::{HashMap, HashSet};
use std::fmt;
use uuid::Uuid;

/// Value of a field that doesn't fit its definition
#[derive(Debug, Clone, PartialEq)]
pub enum ValueError {
    /// The field (e.g. a `Label`) has no value
    NoValue,
    /// The variant of the value doesn't fit the field type
    WrongType {
        expected: &'static str,
    },
    /// The value is assigned by the server (yrs document ids) and can't be set
    ServerAssigned,
    UnknownOption(String),
    /// Free text is only allowed with `allow_other` / `allow_non_gnd`
    OtherNotAllowed,
    /// More than one value without `multiple`
    TooManyValues,
    OutOfRange {
        min: Option<f64>,
        max: Option<f64>,
    },
    TooManyRows(usize),
    InvalidColor,
    /// A group or list row contains a value for a field that doesn't exist
    UnknownField(String),
    /// Error in a field of a group or list row, `path` is e.g. `name` or `2.name`
    Nested {
        path: String,
        error: Box<ValueError>,
    },
}

impl fmt::Display for ValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ValueError::NoValue => write!(f, "this field has no value"),
            ValueError::WrongType { expected } => {
                write!(f, "expected a value of type `{expected}`")
            }
            ValueError::ServerAssigned => write!(f, "this value is assigned by the server"),
            ValueError::UnknownOption(option) => write!(f, "unknown option `{option}`"),
            ValueError::OtherNotAllowed => write!(f, "free text is not allowed"),
            ValueError::TooManyValues => write!(f, "only one value is allowed"),
            ValueError::OutOfRange { min, max } => match (min, max) {
                (Some(min), Some(max)) => write!(f, "must be between {min} and {max}"),
                (Some(min), None) => write!(f, "must be at least {min}"),
                (None, Some(max)) => write!(f, "must be at most {max}"),
                (None, None) => write!(f, "out of range"),
            },
            ValueError::TooManyRows(max) => write!(f, "at most {max} rows are allowed"),
            ValueError::InvalidColor => write!(f, "must be a color like #12abef"),
            ValueError::UnknownField(field) => write!(f, "unknown field `{field}`"),
            ValueError::Nested { path, error } => write!(f, "{path}: {error}"),
        }
    }
}

impl std::error::Error for ValueError {}

/// The serde tag of the [`FieldValue`] variant a field of type `field_type` holds, `None` for
/// fields without a value
pub fn expected_variant(field_type: &FieldType) -> Option<&'static str> {
    Some(match field_type {
        FieldType::Label => return None,
        FieldType::Text { .. }
        | FieldType::Email
        | FieldType::Telephone
        | FieldType::Url
        | FieldType::Color => "text",
        FieldType::Number { floating, .. } => {
            if *floating {
                "float"
            } else {
                "int"
            }
        }
        FieldType::Date => "date",
        FieldType::DateTime => "date_time",
        FieldType::Time => "time",
        FieldType::Checkbox => "bool",
        FieldType::Radio { .. }
        | FieldType::Select {
            multiple: false, ..
        } => "choice",
        FieldType::Select { multiple: true, .. } => "choices",
        FieldType::BlockEditor => "yrs",
        FieldType::Upload { .. } => "files",
        FieldType::FieldGroup { .. } => "group",
        FieldType::List { .. } => "list",
        FieldType::Persons { .. } => "persons",
        FieldType::LanguageSelect { .. } => "languages",
        FieldType::CslStyle => "csl_style",
        FieldType::Ddc => "ddc",
        FieldType::GndTag { .. } => "gnd_tags",
    })
}

/// The serde tag of `value`'s variant
pub fn variant(value: &FieldValue) -> &'static str {
    match value {
        FieldValue::Text(_) => "text",
        FieldValue::Int(_) => "int",
        FieldValue::Float(_) => "float",
        FieldValue::Date(_) => "date",
        FieldValue::DateTime(_) => "date_time",
        FieldValue::Time(_) => "time",
        FieldValue::Bool(_) => "bool",
        FieldValue::Choice(_) => "choice",
        FieldValue::Choices(_) => "choices",
        FieldValue::Yrs(_) => "yrs",
        FieldValue::Files(_) => "files",
        FieldValue::Group(_) => "group",
        FieldValue::List(_) => "list",
        FieldValue::Persons(_) => "persons",
        FieldValue::Languages(_) => "languages",
        FieldValue::CslStyle(_) => "csl_style",
        FieldValue::Ddc(_) => "ddc",
        FieldValue::GndTags(_) => "gnd_tags",
    }
}

/// Whether the variant of `value` fits `field_type` (without looking at options, ranges etc.)
pub fn fits(field_type: &FieldType, value: &FieldValue) -> bool {
    expected_variant(field_type) == Some(variant(value))
}

pub fn find_field<'a>(fields: &'a [Field], name: &str) -> Option<&'a Field> {
    fields.iter().find(|field| field.name == name)
}

/// Checks a value sent by a client against its field. `required` is not enforced, so sections can
/// be filled step by step (see [`missing_required`]).
pub fn validate_value(field: &Field, value: &FieldValue) -> Result<(), ValueError> {
    let Some(expected) = expected_variant(&field.field_type) else {
        return Err(ValueError::NoValue);
    };
    if expected == "yrs" {
        return Err(ValueError::ServerAssigned);
    }
    if variant(value) != expected {
        return Err(ValueError::WrongType { expected });
    }
    let at_most_one = |multiple: bool, len: usize| {
        if !multiple && len > 1 {
            Err(ValueError::TooManyValues)
        } else {
            Ok(())
        }
    };

    match (&field.field_type, value) {
        (FieldType::Color, FieldValue::Text(color)) => {
            let hex = color.strip_prefix('#').unwrap_or("");
            if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(ValueError::InvalidColor);
            }
        }
        (FieldType::Number { min, max, .. }, FieldValue::Int(_) | FieldValue::Float(_)) => {
            let number = match value {
                FieldValue::Int(int) => *int as f64,
                FieldValue::Float(float) => *float,
                _ => unreachable!(),
            };
            if !number.is_finite()
                || matches!(min, Some(min) if number < *min)
                || matches!(max, Some(max) if number > *max)
            {
                return Err(ValueError::OutOfRange {
                    min: *min,
                    max: *max,
                });
            }
        }
        (
            FieldType::Radio {
                options,
                allow_other,
            }
            | FieldType::Select {
                options,
                allow_other,
                ..
            },
            FieldValue::Choice(_) | FieldValue::Choices(_),
        ) => {
            let choices = match value {
                FieldValue::Choice(choice) => std::slice::from_ref(choice),
                FieldValue::Choices(choices) => choices.as_slice(),
                _ => unreachable!(),
            };
            for choice in choices {
                validate_choice(options, *allow_other, choice)?;
            }
        }
        (FieldType::Upload { multiple, .. }, FieldValue::Files(files)) => {
            at_most_one(*multiple, files.len())?
        }
        (FieldType::FieldGroup { fields }, FieldValue::Group(values)) => {
            validate_values(fields, values, "")?
        }
        (
            FieldType::List {
                fields, max_rows, ..
            },
            FieldValue::List(rows),
        ) => {
            if let Some(max) = max_rows
                && rows.len() > *max
            {
                return Err(ValueError::TooManyRows(*max));
            }
            for (index, row) in rows.iter().enumerate() {
                validate_values(fields, row, &format!("{index}."))?;
            }
        }
        (FieldType::Persons { multiple }, FieldValue::Persons(persons)) => {
            at_most_one(*multiple, persons.len())?
        }
        (FieldType::LanguageSelect { multiple }, FieldValue::Languages(languages)) => {
            at_most_one(*multiple, languages.len())?
        }
        (
            FieldType::GndTag {
                multiple,
                allow_non_gnd,
                ..
            },
            FieldValue::GndTags(tags),
        ) => {
            at_most_one(*multiple, tags.len())?;
            if !allow_non_gnd && tags.iter().any(|tag| tag.gnd.is_none()) {
                return Err(ValueError::OtherNotAllowed);
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_choice(
    options: &[SelectOption],
    allow_other: bool,
    choice: &ChoiceValue,
) -> Result<(), ValueError> {
    match choice {
        ChoiceValue::Selected { name } => {
            if options.iter().any(|option| &option.name == name) {
                Ok(())
            } else {
                Err(ValueError::UnknownOption(name.clone()))
            }
        }
        ChoiceValue::Other { .. } if allow_other => Ok(()),
        ChoiceValue::Other { .. } => Err(ValueError::OtherNotAllowed),
    }
}

/// Validates the values of a group or list row, errors are prefixed with `prefix` + field name
fn validate_values(fields: &[Field], values: &FieldValues, prefix: &str) -> Result<(), ValueError> {
    for (name, value) in &values.0 {
        let path = format!("{prefix}{name}");
        let Some(field) = find_field(fields, name) else {
            return Err(ValueError::Nested {
                path,
                error: Box::new(ValueError::UnknownField(name.clone())),
            });
        };
        validate_value(field, value).map_err(|error| ValueError::Nested {
            path,
            error: Box::new(error),
        })?;
    }
    Ok(())
}

/// The values of `values` that fit `fields`, see the compatibility rule in the module docs.
/// Groups and list rows are filtered recursively.
pub fn compatible_values(fields: &[Field], values: &FieldValues) -> FieldValues {
    FieldValues(
        values
            .0
            .iter()
            .filter_map(|(name, value)| {
                let field = find_field(fields, name)?;
                if !fits(&field.field_type, value) {
                    return None;
                }
                let value = match (&field.field_type, value) {
                    (FieldType::FieldGroup { fields }, FieldValue::Group(values)) => {
                        FieldValue::Group(compatible_values(fields, values))
                    }
                    (FieldType::List { fields, .. }, FieldValue::List(rows)) => FieldValue::List(
                        rows.iter()
                            .map(|row| compatible_values(fields, row))
                            .collect(),
                    ),
                    _ => value.clone(),
                };
                Some((name.clone(), value))
            })
            .collect(),
    )
}

/// Whether a field of `field_type` holds yrs documents (itself or inside its field groups)
pub fn holds_docs(field_type: &FieldType) -> bool {
    match field_type {
        FieldType::BlockEditor => true,
        FieldType::FieldGroup { fields } => fields.iter().any(|f| holds_docs(&f.field_type)),
        _ => false,
    }
}

/// Yrs document ids are assigned by the server: removes the `BlockEditor` values in `values`
/// (recursively in field groups) and puts back the ones from `stored`. Used for field groups sent
/// by clients, which can't change or drop the documents inside them; with `stored` = `None` it only
/// strips them, before validating.
pub fn restore_docs(fields: &[Field], values: &mut FieldValues, stored: Option<&FieldValues>) {
    for field in fields {
        let stored_value = stored.and_then(|stored| stored.0.get(&field.name));
        match &field.field_type {
            FieldType::BlockEditor => {
                values.0.remove(&field.name);
                if let Some(value @ FieldValue::Yrs(_)) = stored_value {
                    values.0.insert(field.name.clone(), value.clone());
                }
            }
            FieldType::FieldGroup { fields } => {
                let stored_group = match stored_value {
                    Some(FieldValue::Group(group)) => Some(group),
                    _ => None,
                };
                match values.0.get_mut(&field.name) {
                    Some(FieldValue::Group(group)) => restore_docs(fields, group, stored_group),
                    // not a group, rejected by the validation
                    Some(_) => {}
                    None => {
                        let mut group = FieldValues::default();
                        restore_docs(fields, &mut group, stored_group);
                        if !group.0.is_empty() {
                            values
                                .0
                                .insert(field.name.clone(), FieldValue::Group(group));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// A `required` field without a (compatible) value
#[derive(Debug, Clone, PartialEq)]
pub struct MissingField {
    pub section_id: Uuid,
    pub view: String,
    /// Field name, prefixed with the names of the surrounding groups (`group.field`)
    pub field: String,
}

/// The `required` fields without a value in `section` and all sections below it. Only used for
/// export warnings, saving never requires values.
pub fn missing_required(layout: &TemplateLayout, section: &Section) -> Vec<MissingField> {
    let mut missing = Vec::new();
    collect_missing(layout, section, &mut missing);
    missing
}

fn collect_missing(layout: &TemplateLayout, section: &Section, missing: &mut Vec<MissingField>) {
    if let Some(view) = layout.view(&section.view) {
        let values = compatible_values(&view.fields, &section.values);
        missing_in_fields(&view.fields, &values, "", &mut |field| {
            missing.push(MissingField {
                section_id: section.id,
                view: section.view.clone(),
                field,
            })
        });
    }
    for sub_section in section.sub_sections.values() {
        collect_missing(layout, sub_section, missing);
    }
    for child in &section.children {
        collect_missing(layout, child, missing);
    }
}

fn missing_in_fields(
    fields: &[Field],
    values: &FieldValues,
    prefix: &str,
    report: &mut dyn FnMut(String),
) {
    for field in fields {
        let value = values.0.get(&field.name);
        if field.required && value.is_none_or(is_empty) {
            report(format!("{prefix}{}", field.name));
        }
        if let (FieldType::FieldGroup { fields }, Some(FieldValue::Group(values))) =
            (&field.field_type, value)
        {
            missing_in_fields(fields, values, &format!("{prefix}{}.", field.name), report);
        }
    }
}

/// Whether a value counts as missing for `required`
fn is_empty(value: &FieldValue) -> bool {
    match value {
        FieldValue::Text(text) | FieldValue::CslStyle(text) | FieldValue::Ddc(text) => {
            text.trim().is_empty()
        }
        FieldValue::Choices(values) => values.is_empty(),
        FieldValue::Files(values) => values.is_empty(),
        FieldValue::List(values) => values.is_empty(),
        FieldValue::Persons(values) => values.is_empty(),
        FieldValue::Languages(values) => values.is_empty(),
        FieldValue::GndTags(values) => values.is_empty(),
        _ => false,
    }
}

impl TemplateLayout {
    pub fn view(&self, name: &str) -> Option<&View> {
        self.views.iter().find(|view| view.name == name)
    }
}

/// Creates a new section of `view`, including the sections of its (transitive) `sub_views`, and
/// a new yrs document id for every `BlockEditor` field (also inside field groups). `None` if the
/// view doesn't exist.
pub fn instantiate(layout: &TemplateLayout, view: &str) -> Option<Section> {
    instantiate_on_path(layout, view, &mut HashSet::new())
}

/// `path` guards against sub view cycles, which [`TemplateData::validate`] rejects anyway
///
/// [`TemplateData::validate`]: crate::templates_editor::template::TemplateData::validate
fn instantiate_on_path<'a>(
    layout: &'a TemplateLayout,
    view: &str,
    path: &mut HashSet<&'a str>,
) -> Option<Section> {
    let view = layout.view(view)?;
    if !path.insert(view.name.as_str()) {
        return None;
    }
    let mut values = FieldValues::default();
    add_missing_docs(&view.fields, &mut values);
    let sub_sections = view
        .sub_views
        .iter()
        .filter_map(|name| Some((name.clone(), instantiate_on_path(layout, name, path)?)))
        .collect();
    path.remove(view.name.as_str());
    Some(Section {
        id: Uuid::new_v4(),
        view: view.name.clone(),
        values,
        sub_sections,
        children: vec![],
    })
}

/// Gives every `BlockEditor` field in `fields` (also inside field groups) without a value a new
/// yrs document id. Returns whether a value was added. Values of other variants are kept (see the
/// compatibility rule), so such a field stays without document.
fn add_missing_docs(fields: &[Field], values: &mut FieldValues) -> bool {
    let mut changed = false;
    for field in fields {
        match &field.field_type {
            FieldType::BlockEditor => {
                if !values.0.contains_key(&field.name) {
                    values
                        .0
                        .insert(field.name.clone(), FieldValue::Yrs(Uuid::new_v4()));
                    changed = true;
                }
            }
            FieldType::FieldGroup { fields } => {
                let group = values
                    .0
                    .entry(field.name.clone())
                    .or_insert_with(|| FieldValue::Group(FieldValues::default()));
                if let FieldValue::Group(group_values) = group {
                    changed |= add_missing_docs(fields, group_values);
                }
                // don't store empty groups for groups without block editors
                if matches!(values.0.get(&field.name), Some(FieldValue::Group(group)) if group.0.is_empty())
                {
                    values.0.remove(&field.name);
                }
            }
            _ => {}
        }
    }
    changed
}

/// Change made by [`reconcile`]
#[derive(Debug, Clone, PartialEq)]
pub enum Reconciled {
    /// A new section (with its whole subtree) was added. `slot` is the root view name for root
    /// sections (`parent_id` is `None`) and the sub view name for sub sections.
    Section {
        parent_id: Option<Uuid>,
        slot: String,
        section: Section,
    },
    /// The top level field `field` of an existing section got a new value (a new yrs document id,
    /// or a field group containing one)
    Field {
        section_id: Uuid,
        field: String,
        value: FieldValue,
    },
}

/// Adds what `layout` requires but `tree` lacks: sections of root views and sub views, and yrs
/// document ids of `BlockEditor` fields. Never removes anything: sections and values that don't
/// fit the layout are kept (sections are shown as orphaned, see [`orphaned`]). Returns the
/// changes, which are already applied to `tree`.
pub fn reconcile(layout: &TemplateLayout, tree: &mut ProjectViews) -> Vec<Reconciled> {
    let mut changes = Vec::new();
    for name in &layout.root_views {
        match tree.0.get_mut(name) {
            Some(section) => reconcile_section(layout, section, &mut HashSet::new(), &mut changes),
            None => {
                if let Some(section) = instantiate(layout, name) {
                    changes.push(Reconciled::Section {
                        parent_id: None,
                        slot: name.clone(),
                        section: section.clone(),
                    });
                    tree.0.insert(name.clone(), section);
                }
            }
        }
    }
    changes
}

fn reconcile_section<'a>(
    layout: &'a TemplateLayout,
    section: &mut Section,
    path: &mut HashSet<&'a str>,
    changes: &mut Vec<Reconciled>,
) {
    let Some(view) = layout.view(&section.view) else {
        // orphaned, left as it is
        return;
    };
    if !path.insert(view.name.as_str()) {
        return;
    }

    for field in &view.fields {
        let mut values = FieldValues(
            section
                .values
                .0
                .get(&field.name)
                .map(|value| HashMap::from([(field.name.clone(), value.clone())]))
                .unwrap_or_default(),
        );
        if add_missing_docs(std::slice::from_ref(field), &mut values) {
            let value = values
                .0
                .remove(&field.name)
                .expect("added by add_missing_docs");
            section.values.0.insert(field.name.clone(), value.clone());
            changes.push(Reconciled::Field {
                section_id: section.id,
                field: field.name.clone(),
                value,
            });
        }
    }

    for name in &view.sub_views {
        match section.sub_sections.get_mut(name) {
            Some(sub_section) => reconcile_section(layout, sub_section, path, changes),
            None => {
                if let Some(sub_section) = instantiate(layout, name) {
                    changes.push(Reconciled::Section {
                        parent_id: Some(section.id),
                        slot: name.clone(),
                        section: sub_section.clone(),
                    });
                    section.sub_sections.insert(name.clone(), sub_section);
                }
            }
        }
    }
    path.remove(view.name.as_str());

    for child in &mut section.children {
        reconcile_section(layout, child, &mut HashSet::new(), changes);
    }
}

/// Where a section sits in the tree, used to decide whether it still fits the layout
pub enum Placement<'a> {
    /// Section of the root view `slot`
    Root { slot: &'a str },
    /// Section of the sub view `slot` of a section of the view `parent_view`
    Sub { parent_view: &'a str, slot: &'a str },
    /// Child of a section of the view `parent_view`
    Child { parent_view: &'a str },
}

/// Whether a section of `view` at `placement` doesn't fit `layout` (any more), e.g. after
/// switching the template. Orphaned sections are kept, but are only offered for deletion and
/// skipped by the export. Descendants of orphaned sections are orphaned as well, which callers
/// walking the tree have to propagate.
pub fn orphaned(layout: &TemplateLayout, view: &str, placement: Placement) -> bool {
    if layout.view(view).is_none() {
        return true;
    }
    match placement {
        Placement::Root { slot } => slot != view || !layout.root_views.iter().any(|v| v == slot),
        Placement::Sub { parent_view, slot } => {
            slot != view
                || !layout
                    .view(parent_view)
                    .is_some_and(|parent| parent.sub_views.iter().any(|v| v == slot))
        }
        Placement::Child { parent_view } => !layout
            .view(parent_view)
            .is_some_and(|parent| parent.addable_views.iter().any(|v| v == view)),
    }
}

/// References from values to other entities, each with the path of its field (`field`,
/// `group.field` or `list.2.field`)
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Refs {
    /// Persons referenced by id (free-form names are not included)
    pub persons: Vec<(Uuid, String)>,
    /// Yrs documents of block editors
    pub docs: Vec<(Uuid, String)>,
    /// Uploaded files
    pub files: Vec<(Uuid, String)>,
}

/// Collects the references of all values, including values that don't fit the layout (they still
/// own their documents and keep persons from being deleted without converting them to names).
pub fn collect_refs(values: &FieldValues) -> Refs {
    let mut refs = Refs::default();
    collect_refs_into(values, "", &mut refs);
    refs
}

fn collect_refs_into(values: &FieldValues, prefix: &str, refs: &mut Refs) {
    for (name, value) in &values.0 {
        let path = format!("{prefix}{name}");
        match value {
            FieldValue::Persons(persons) => {
                for person in persons {
                    if let PersonUuidOrString::PersonUuid(id) = person {
                        refs.persons.push((*id, path.clone()));
                    }
                }
            }
            FieldValue::Yrs(id) => refs.docs.push((*id, path)),
            FieldValue::Files(files) => {
                for file in files {
                    refs.files.push((file.id, path.clone()));
                }
            }
            FieldValue::Group(values) => collect_refs_into(values, &format!("{path}."), refs),
            FieldValue::List(rows) => {
                for (index, row) in rows.iter().enumerate() {
                    collect_refs_into(row, &format!("{path}.{index}."), refs);
                }
            }
            _ => {}
        }
    }
}

/// Replaces the references to `person_id` with `name` (recursively). Returns whether something
/// changed.
pub fn replace_person(values: &mut FieldValues, person_id: Uuid, name: &str) -> bool {
    let mut changed = false;
    for value in values.0.values_mut() {
        match value {
            FieldValue::Persons(persons) => {
                for person in persons {
                    if matches!(person, PersonUuidOrString::PersonUuid(id) if *id == person_id) {
                        *person = PersonUuidOrString::NameString(name.to_string());
                        changed = true;
                    }
                }
            }
            FieldValue::Group(values) => changed |= replace_person(values, person_id, name),
            FieldValue::List(rows) => {
                for row in rows {
                    changed |= replace_person(row, person_id, name);
                }
            }
            _ => {}
        }
    }
    changed
}

/// Location of the field with a role, relative to a section of the view it was searched in
#[derive(Debug, Clone)]
pub struct RoleField<'a> {
    /// Sub view names leading from the section to the sub section holding the field, empty if the
    /// field is in the section itself
    pub sub_path: Vec<String>,
    /// Names of the surrounding field groups followed by the field's name
    pub field_path: Vec<String>,
    pub field: &'a Field,
}

/// Finds the field with `role` in `view`, its (transitive) sub views and their field groups
pub fn role_field<'a>(
    layout: &'a TemplateLayout,
    view: &str,
    role: FieldRole,
) -> Option<RoleField<'a>> {
    role_field_on_path(layout, view, role, &mut HashSet::new())
}

fn role_field_on_path<'a>(
    layout: &'a TemplateLayout,
    view: &str,
    role: FieldRole,
    path: &mut HashSet<&'a str>,
) -> Option<RoleField<'a>> {
    let view = layout.view(view)?;
    if !path.insert(view.name.as_str()) {
        return None;
    }
    if let Some((field_path, field)) = role_in_fields(&view.fields, role) {
        return Some(RoleField {
            sub_path: vec![],
            field_path,
            field,
        });
    }
    for name in &view.sub_views {
        if let Some(mut found) = role_field_on_path(layout, name, role, path) {
            found.sub_path.insert(0, name.clone());
            return Some(found);
        }
    }
    None
}

fn role_in_fields(fields: &[Field], role: FieldRole) -> Option<(Vec<String>, &Field)> {
    for field in fields {
        if field.role == Some(role) {
            return Some((vec![field.name.clone()], field));
        }
        if let FieldType::FieldGroup { fields } = &field.field_type
            && let Some((mut path, found)) = role_in_fields(fields, role)
        {
            path.insert(0, field.name.clone());
            return Some((path, found));
        }
    }
    None
}

impl RoleField<'_> {
    /// The section holding the field: `section` or one of its sub sections
    pub fn section<'s>(&self, section: &'s Section) -> Option<&'s Section> {
        self.sub_path
            .iter()
            .try_fold(section, |section, name| section.sub_sections.get(name))
    }

    pub fn section_mut<'s>(&self, section: &'s mut Section) -> Option<&'s mut Section> {
        self.sub_path
            .iter()
            .try_fold(section, |section, name| section.sub_sections.get_mut(name))
    }

    /// The field's value in `section` (the section of the view the field was searched in), `None`
    /// if missing or not fitting the field
    pub fn get<'s>(&self, section: &'s Section) -> Option<&'s FieldValue> {
        let (last, groups) = self.field_path.split_last()?;
        let mut values = &self.section(section)?.values;
        for group in groups {
            match values.0.get(group)? {
                FieldValue::Group(group_values) => values = group_values,
                _ => return None,
            }
        }
        values
            .0
            .get(last)
            .filter(|value| fits(&self.field.field_type, value))
    }

    /// Sets the field's value in `section`, creating surrounding groups. Returns the id of the
    /// changed section and the changed top level field with its new value, or `None` if the
    /// section or a group holding an incompatible value is in the way.
    pub fn set(
        &self,
        section: &mut Section,
        value: FieldValue,
    ) -> Option<(Uuid, String, FieldValue)> {
        let (last, groups) = self.field_path.split_last()?;
        let target = self.section_mut(section)?;
        let mut values = &mut target.values;
        for group in groups {
            let entry = values
                .0
                .entry(group.clone())
                .or_insert_with(|| FieldValue::Group(FieldValues::default()));
            match entry {
                FieldValue::Group(group_values) => values = group_values,
                _ => return None,
            }
        }
        values.0.insert(last.clone(), value);
        let top = self.field_path[0].clone();
        let top_value = target.values.0.get(&top)?.clone();
        Some((target.id, top, top_value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates_editor::legacy_template::*;
    use crate::templates_editor::template::UploadedFile;
    use serde_json::json;

    fn layout(json: serde_json::Value) -> TemplateLayout {
        serde_json::from_value(json).unwrap()
    }

    fn field(json: serde_json::Value) -> Field {
        serde_json::from_value(json).unwrap()
    }

    fn value(json: serde_json::Value) -> FieldValue {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn validates_simple_values() {
        let text = field(json!({"name": "t", "type": "text"}));
        assert_eq!(validate_value(&text, &FieldValue::Text("x".into())), Ok(()));
        assert_eq!(
            validate_value(&text, &FieldValue::Int(1)),
            Err(ValueError::WrongType { expected: "text" })
        );

        let label = field(json!({"name": "l", "type": "label"}));
        assert_eq!(
            validate_value(&label, &FieldValue::Text("x".into())),
            Err(ValueError::NoValue)
        );

        let color = field(json!({"name": "c", "type": "color"}));
        assert_eq!(
            validate_value(&color, &FieldValue::Text("#a0B1c2".into())),
            Ok(())
        );
        for invalid in ["a0b1c2", "#a0b1c", "#a0b1cg", "#a0b1c2d"] {
            assert_eq!(
                validate_value(&color, &FieldValue::Text(invalid.into())),
                Err(ValueError::InvalidColor),
                "{invalid}"
            );
        }

        let number = field(json!({"name": "n", "type": "number", "min": 0, "max": 10}));
        assert_eq!(validate_value(&number, &FieldValue::Int(10)), Ok(()));
        assert!(matches!(
            validate_value(&number, &FieldValue::Int(11)),
            Err(ValueError::OutOfRange { .. })
        ));
        assert_eq!(
            validate_value(&number, &FieldValue::Float(1.0)),
            Err(ValueError::WrongType { expected: "int" })
        );
        let floating = field(json!({"name": "n", "type": "number", "floating": true, "min": 0.5}));
        assert!(matches!(
            validate_value(&floating, &FieldValue::Float(0.25)),
            Err(ValueError::OutOfRange { .. })
        ));
        assert!(matches!(
            validate_value(&floating, &FieldValue::Float(f64::NAN)),
            Err(ValueError::OutOfRange { .. })
        ));

        let editor = field(json!({"name": "e", "type": "block_editor"}));
        assert_eq!(
            validate_value(&editor, &FieldValue::Yrs(Uuid::new_v4())),
            Err(ValueError::ServerAssigned)
        );
    }

    #[test]
    fn validates_choices_and_multiplicity() {
        let select = field(json!({
            "name": "s", "type": "select", "multiple": true,
            "options": [{"name": "a"}, {"name": "b"}]
        }));
        assert_eq!(
            validate_value(
                &select,
                &value(json!({"type": "choices", "value": [
                    {"type": "selected", "name": "a"}, {"type": "selected", "name": "b"}
                ]}))
            ),
            Ok(())
        );
        assert_eq!(
            validate_value(
                &select,
                &value(json!({"type": "choices", "value": [{"type": "selected", "name": "c"}]}))
            ),
            Err(ValueError::UnknownOption("c".into()))
        );
        assert_eq!(
            validate_value(
                &select,
                &value(json!({"type": "choices", "value": [{"type": "other", "text": "c"}]}))
            ),
            Err(ValueError::OtherNotAllowed)
        );
        assert_eq!(
            validate_value(
                &select,
                &value(json!({"type": "choice", "value": {"type": "selected", "name": "a"}}))
            ),
            Err(ValueError::WrongType {
                expected: "choices"
            })
        );

        let radio =
            field(json!({"name": "r", "type": "radio", "options": [], "allow_other": true}));
        assert_eq!(
            validate_value(
                &radio,
                &value(json!({"type": "choice", "value": {"type": "other", "text": "x"}}))
            ),
            Ok(())
        );

        let persons = field(json!({"name": "p", "type": "persons"}));
        assert_eq!(
            validate_value(
                &persons,
                &FieldValue::Persons(vec![
                    PersonUuidOrString::NameString("a".into()),
                    PersonUuidOrString::NameString("b".into())
                ])
            ),
            Err(ValueError::TooManyValues)
        );

        let gnd = field(json!({"name": "g", "type": "gnd_tag", "multiple": true}));
        assert_eq!(
            validate_value(
                &gnd,
                &value(json!({"type": "gnd_tags", "value": [{"title": "x", "gnd": null}]}))
            ),
            Err(ValueError::OtherNotAllowed)
        );
    }

    #[test]
    fn validates_groups_and_lists_recursively() {
        let list = field(json!({
            "name": "l", "type": "list", "max_rows": 2,
            "fields": [{"name": "g", "type": "field_group", "fields": [{"name": "n", "type": "number"}]}]
        }));
        let row = |n: serde_json::Value| json!({"g": {"type": "group", "value": {"n": n}}});
        assert_eq!(
            validate_value(
                &list,
                &value(json!({"type": "list", "value": [row(json!({"type": "int", "value": 1}))]}))
            ),
            Ok(())
        );
        assert_eq!(
            validate_value(
                &list,
                &value(json!({"type": "list", "value": [
                    row(json!({"type": "int", "value": 1})),
                    row(json!({"type": "text", "value": "x"}))
                ]}))
            ),
            Err(ValueError::Nested {
                path: "1.g".into(),
                error: Box::new(ValueError::Nested {
                    path: "n".into(),
                    error: Box::new(ValueError::WrongType { expected: "int" })
                })
            })
        );
        assert_eq!(
            validate_value(
                &list,
                &value(json!({"type": "list", "value": [{}, {}, {}]}))
            ),
            Err(ValueError::TooManyRows(2))
        );
        assert!(matches!(
            validate_value(&list, &value(json!({"type": "list", "value": [{"x": {"type": "int", "value": 1}}]}))),
            Err(ValueError::Nested { error, .. }) if *error == ValueError::UnknownField("x".into())
        ));
    }

    #[test]
    fn filters_incompatible_values() {
        let fields: Vec<Field> = serde_json::from_value(json!([
            {"name": "t", "type": "text"},
            {"name": "g", "type": "field_group", "fields": [{"name": "b", "type": "checkbox"}]}
        ]))
        .unwrap();
        let values: FieldValues = serde_json::from_value(json!({
            "t": {"type": "int", "value": 1},
            "gone": {"type": "text", "value": "x"},
            "g": {"type": "group", "value": {
                "b": {"type": "bool", "value": true},
                "c": {"type": "bool", "value": true}
            }}
        }))
        .unwrap();
        let filtered = compatible_values(&fields, &values);
        assert_eq!(
            serde_json::to_value(filtered).unwrap(),
            json!({"g": {"type": "group", "value": {"b": {"type": "bool", "value": true}}}})
        );
    }

    fn nested_layout() -> TemplateLayout {
        layout(json!({
            "root_views": ["book"],
            "views": [
                {"name": "book", "sub_views": ["front"], "addable_views": ["chapter"],
                 "fields": [{"name": "title", "type": "text", "role": "title", "required": true}]},
                {"name": "front", "fields": [
                    {"name": "g", "type": "field_group", "fields": [
                        {"name": "intro", "type": "block_editor"},
                        {"name": "who", "type": "persons", "role": "authors", "multiple": true}
                    ]}
                ]},
                {"name": "chapter", "addable_views": ["chapter"],
                 "fields": [{"name": "content", "type": "block_editor", "role": "content"}]}
            ]
        }))
    }

    #[test]
    fn instantiates_sub_views_and_documents() {
        let layout = nested_layout();
        let book = instantiate(&layout, "book").unwrap();
        assert!(book.values.0.is_empty());
        let front = &book.sub_sections["front"];
        let FieldValue::Group(group) = &front.values.0["g"] else {
            panic!("group expected");
        };
        assert!(matches!(group.0["intro"], FieldValue::Yrs(_)));
        assert_eq!(group.0.len(), 1);

        let chapter = instantiate(&layout, "chapter").unwrap();
        assert!(matches!(chapter.values.0["content"], FieldValue::Yrs(_)));
        assert!(instantiate(&layout, "missing").is_none());
    }

    #[test]
    fn reconcile_adds_missing_parts_only() {
        let old = nested_layout();
        let mut tree = ProjectViews::default();
        let changes = reconcile(&old, &mut tree);
        assert!(
            matches!(&changes[..], [Reconciled::Section { parent_id: None, slot, .. }] if slot == "book")
        );
        assert!(reconcile(&old, &mut tree).is_empty());

        let book_id = tree.0["book"].id;
        let mut chapter = instantiate(&old, "chapter").unwrap();
        chapter
            .values
            .0
            .insert("old".into(), FieldValue::Text("kept".into()));
        tree.0.get_mut("book").unwrap().children.push(chapter);

        // a new sub view and a second block editor in chapters
        let mut new = nested_layout();
        new.views[0].sub_views.push("back".into());
        new.views
            .push(serde_json::from_value(json!({"name": "back"})).unwrap());
        new.views[2].fields.push(
            serde_json::from_value(json!({"name": "notes", "type": "block_editor"})).unwrap(),
        );
        let changes = reconcile(&new, &mut tree);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert!(changes.iter().any(|change| matches!(
            change,
            Reconciled::Section { parent_id: Some(id), slot, .. } if *id == book_id && slot == "back"
        )));
        assert!(changes.iter().any(|change| matches!(
            change,
            Reconciled::Field { field, value: FieldValue::Yrs(_), .. } if field == "notes"
        )));
        let chapter = &tree.0["book"].children[0];
        assert_eq!(chapter.values.0["old"], FieldValue::Text("kept".into()));
        assert!(reconcile(&new, &mut tree).is_empty());

        // switching back keeps the sub section of the removed sub view
        assert!(reconcile(&old, &mut tree).is_empty());
        assert!(tree.0["book"].sub_sections.contains_key("back"));
    }

    #[test]
    fn detects_orphaned_sections() {
        let layout = nested_layout();
        assert!(!orphaned(&layout, "book", Placement::Root { slot: "book" }));
        assert!(orphaned(
            &layout,
            "chapter",
            Placement::Root { slot: "chapter" }
        ));
        assert!(!orphaned(
            &layout,
            "front",
            Placement::Sub {
                parent_view: "book",
                slot: "front"
            }
        ));
        assert!(orphaned(
            &layout,
            "front",
            Placement::Sub {
                parent_view: "chapter",
                slot: "front"
            }
        ));
        assert!(!orphaned(
            &layout,
            "chapter",
            Placement::Child {
                parent_view: "chapter"
            }
        ));
        assert!(orphaned(
            &layout,
            "front",
            Placement::Child {
                parent_view: "book"
            }
        ));
        assert!(orphaned(
            &layout,
            "section",
            Placement::Child {
                parent_view: "book"
            }
        ));
    }

    #[test]
    fn collects_and_replaces_refs() {
        let person = Uuid::new_v4();
        let doc = Uuid::new_v4();
        let file = Uuid::new_v4();
        let mut values = FieldValues(HashMap::from([
            ("content".to_string(), FieldValue::Yrs(doc)),
            (
                "cover".to_string(),
                FieldValue::Files(vec![UploadedFile {
                    id: file,
                    filename: "a.png".into(),
                }]),
            ),
            (
                "rows".to_string(),
                FieldValue::List(vec![FieldValues(HashMap::from([(
                    "g".to_string(),
                    FieldValue::Group(FieldValues(HashMap::from([(
                        "p".to_string(),
                        FieldValue::Persons(vec![
                            PersonUuidOrString::PersonUuid(person),
                            PersonUuidOrString::NameString("x".into()),
                        ]),
                    )]))),
                )]))]),
            ),
        ]));
        let refs = collect_refs(&values);
        assert_eq!(refs.persons, vec![(person, "rows.0.g.p".to_string())]);
        assert_eq!(refs.docs, vec![(doc, "content".to_string())]);
        assert_eq!(refs.files, vec![(file, "cover".to_string())]);

        assert!(replace_person(&mut values, person, "Ada"));
        assert!(collect_refs(&values).persons.is_empty());
        assert!(!replace_person(&mut values, person, "Ada"));
    }

    #[test]
    fn finds_role_fields_in_sub_views_and_groups() {
        let layout = nested_layout();
        let found = role_field(&layout, "book", FieldRole::Authors).unwrap();
        assert_eq!(found.sub_path, vec!["front"]);
        assert_eq!(found.field_path, vec!["g", "who"]);
        assert!(role_field(&layout, "chapter", FieldRole::Authors).is_none());

        let mut book = instantiate(&layout, "book").unwrap();
        let persons = FieldValue::Persons(vec![PersonUuidOrString::NameString("Ada".into())]);
        let (section_id, top, top_value) = found.set(&mut book, persons.clone()).unwrap();
        assert_eq!(section_id, book.sub_sections["front"].id);
        assert_eq!(top, "g");
        let FieldValue::Group(group) = top_value else {
            panic!("group expected")
        };
        assert_eq!(group.0.len(), 2, "keeps the block editor");
        assert_eq!(found.get(&book), Some(&persons));

        let legacy = legacy_layout();
        let csl = role_field(&legacy, SETTINGS_VIEW, FieldRole::CitationLanguage).unwrap();
        assert_eq!(csl.field_path, vec![CSL_LANGUAGE]);
    }

    #[test]
    fn keeps_the_documents_of_field_groups() {
        let fields: Vec<Field> = serde_json::from_value(json!([
            {"name": "g", "type": "field_group", "fields": [
                {"name": "text", "type": "text"},
                {"name": "doc", "type": "block_editor"}
            ]}
        ]))
        .unwrap();
        assert!(holds_docs(&fields[0].field_type));
        let doc = Uuid::new_v4();
        let stored: FieldValues = serde_json::from_value(json!({
            "g": {"type": "group", "value": {"doc": {"type": "yrs", "value": doc}}}
        }))
        .unwrap();
        let mut sent: FieldValues = serde_json::from_value(json!({
            "g": {"type": "group", "value": {
                "text": {"type": "text", "value": "x"},
                "doc": {"type": "yrs", "value": Uuid::new_v4()}
            }}
        }))
        .unwrap();
        restore_docs(&fields, &mut sent, None);
        assert_eq!(validate_value(&fields[0], &sent.0["g"]), Ok(()));
        restore_docs(&fields, &mut sent, Some(&stored));
        let FieldValue::Group(group) = &sent.0["g"] else {
            panic!("group expected")
        };
        assert_eq!(group.0["doc"], FieldValue::Yrs(doc));
        assert_eq!(group.0["text"], FieldValue::Text("x".into()));

        // removing the group keeps the document
        let mut removed = FieldValues::default();
        restore_docs(&fields, &mut removed, Some(&stored));
        assert_eq!(removed, stored);
    }

    #[test]
    fn reports_missing_required_fields() {
        let layout = nested_layout();
        let mut book = instantiate(&layout, "book").unwrap();
        let missing = missing_required(&layout, &book);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].field, "title");
        book.values
            .0
            .insert("title".into(), FieldValue::Text("  ".into()));
        assert_eq!(missing_required(&layout, &book).len(), 1);
        book.values
            .0
            .insert("title".into(), FieldValue::Text("Book".into()));
        assert!(missing_required(&layout, &book).is_empty());
    }
}
