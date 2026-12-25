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
    ChoiceValue, Field, FieldRole, FieldType, FieldValue, FieldValueKind, FieldValues,
    ProjectViews, Section, SelectOption, TemplateLayout, View,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use uuid::Uuid;

/// Value of a field that doesn't fit its definition
#[derive(Debug, Clone, PartialEq)]
pub enum ValueError {
    /// The field (e.g. a `Label`) has no value
    NoValue,
    /// The variant of the value doesn't fit the field type
    WrongType {
        expected: FieldValueKind,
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

/// Whether the variant of `value` fits `field_type` (without looking at options, ranges etc.)
pub fn fits(field_type: &FieldType, value: &FieldValue) -> bool {
    FieldValueKind::of_type(field_type) == Some(FieldValueKind::from(value))
}

pub fn find_field<'a>(fields: &'a [Field], name: &str) -> Option<&'a Field> {
    fields.iter().find(|field| field.name == name)
}

/// Checks a value sent by a client against its field. `required` is not enforced, so sections can
/// be filled step by step (see [`missing_required`]).
pub fn validate_value(field: &Field, value: &FieldValue) -> Result<(), ValueError> {
    let Some(expected) = FieldValueKind::of_type(&field.field_type) else {
        return Err(ValueError::NoValue);
    };
    if expected == FieldValueKind::Yrs {
        return Err(ValueError::ServerAssigned);
    }
    if FieldValueKind::from(value) != expected {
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
        (FieldType::FieldGroup { fields, .. }, FieldValue::Group(values)) => {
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
pub fn validate_values(
    fields: &[Field],
    values: &FieldValues,
    prefix: &str,
) -> Result<(), ValueError> {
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
    split_values(fields, values.clone()).0
}

/// Splits `values` into the ones that fit `fields` (groups and list rows filtered recursively,
/// see [`compatible_values`]) and the top level ones the editor can't show: their field doesn't
/// exist in `fields` (any more) or they don't fit it, see the compatibility rule in the module docs.
pub fn split_values(fields: &[Field], values: FieldValues) -> (FieldValues, FieldValues) {
    let mut compatible = FieldValues::default();
    let mut incompatible = FieldValues::default();
    for (name, value) in values.0 {
        match find_field(fields, &name) {
            Some(field) if fits(&field.field_type, &value) => {
                let value = match (&field.field_type, value) {
                    (FieldType::FieldGroup { fields, .. }, FieldValue::Group(values)) => {
                        FieldValue::Group(split_values(fields, values).0)
                    }
                    (FieldType::List { fields, .. }, FieldValue::List(rows)) => FieldValue::List(
                        rows.into_iter()
                            .map(|row| split_values(fields, row).0)
                            .collect(),
                    ),
                    (_, value) => value,
                };
                compatible.0.insert(name, value);
            }
            _ => {
                incompatible.0.insert(name, value);
            }
        }
    }
    (compatible, incompatible)
}

/// Whether a field of `field_type` holds yrs documents (itself or inside its field groups)
pub fn holds_docs(field_type: &FieldType) -> bool {
    match field_type {
        FieldType::BlockEditor => true,
        FieldType::FieldGroup { fields, .. } => fields.iter().any(|f| holds_docs(&f.field_type)),
        _ => false,
    }
}

/// Removes the `BlockEditor` values in `values` (recursively in field groups): yrs document ids
/// are assigned by the server, so clients can't set them.
fn strip_docs(fields: &[Field], values: &mut FieldValues) {
    for field in fields {
        match (&field.field_type, values.0.get_mut(&field.name)) {
            (FieldType::BlockEditor, Some(_)) => {
                values.0.remove(&field.name);
            }
            (FieldType::FieldGroup { fields, .. }, Some(FieldValue::Group(group))) => {
                strip_docs(fields, group)
            }
            _ => {}
        }
    }
}

/// Merges the stored values of a field group into the `values` a client sent for it: the
/// documents of block editors are put back (clients can't change or drop them), and values the
/// client can't see (their field doesn't exist or they don't fit it, see the compatibility rule)
/// are kept unless the client sent a value for the same field. Lists with rows holding values the
/// client can't see are moved aside to `<name>_previous[_n]`.
fn merge_stored(fields: &[Field], values: &mut FieldValues, stored: &FieldValues) {
    for (name, stored_value) in &stored.0 {
        let Some(field) = find_field(fields, name) else {
            values
                .0
                .entry(name.clone())
                .or_insert_with(|| stored_value.clone());
            continue;
        };
        match (&field.field_type, stored_value) {
            (FieldType::BlockEditor, FieldValue::Yrs(_)) => {
                values.0.insert(name.clone(), stored_value.clone());
            }
            (FieldType::FieldGroup { fields, .. }, FieldValue::Group(stored_group)) => {
                match values.0.get_mut(name) {
                    Some(FieldValue::Group(group)) => merge_stored(fields, group, stored_group),
                    Some(_) => {}
                    None => {
                        let mut group = FieldValues::default();
                        merge_stored(fields, &mut group, stored_group);
                        // the compatible values of the removed group are dropped
                        if !group.0.is_empty() {
                            values.0.insert(name.clone(), FieldValue::Group(group));
                        }
                    }
                }
            }
            _ if !fits(&field.field_type, stored_value) => {
                values
                    .0
                    .entry(name.clone())
                    .or_insert_with(|| stored_value.clone());
            }
            // the client replaces the list as a whole, see `apply_client_values`
            _ if hides_list_values(&field.field_type, stored_value) => {
                let key = free_key(&format!("{name}_previous"), |key| {
                    values.0.contains_key(key)
                        || stored.0.contains_key(key)
                        || find_field(fields, key).is_some()
                });
                values.0.insert(key, stored_value.clone());
            }
            _ => {}
        }
    }
}

/// `base`, or `base_2`, `base_3`, … – the first one for which `taken` is false
pub fn free_key(base: &str, taken: impl Fn(&str) -> bool) -> String {
    (1..)
        .map(|n| match n {
            1 => base.to_string(),
            n => format!("{base}_{n}"),
        })
        .find(|key| !taken(key))
        .expect("there is a free key")
}

/// Changes a client wants to make to the top level fields of a section, checked by
/// [`apply_client_values`]
#[derive(Debug, Default, PartialEq)]
pub struct ClientWrite {
    pub set: FieldValues,
    pub remove: Vec<String>,
}

/// Checks the values a client sent for the top level fields of a section of `view` (`None`
/// removes a value) and merges them with the `stored` values of the section. Block editor
/// documents are assigned by the server, so they can't be set; field groups keep their documents
/// and the values the client can't see (see [`merge_stored`]). A stored value that doesn't fit
/// its field (e.g. after the field's type changed), or a list with rows holding values the client
/// can't see, is moved aside to a free `<name>_previous[_n]` before it is overwritten or removed,
/// see the compatibility rule. HTML of `html` text fields is sanitized. Errors are keyed by field
/// name.
pub fn apply_client_values(
    view: &View,
    stored: &FieldValues,
    patch: impl IntoIterator<Item = (String, Option<FieldValue>)>,
) -> Result<ClientWrite, BTreeMap<String, String>> {
    let mut write = ClientWrite::default();
    let mut errors = BTreeMap::new();
    let patch: Vec<(String, Option<FieldValue>)> = patch.into_iter().collect();
    // a key for a moved aside value must not be the name of a field or a value written now
    let taken = |key: &str, aside: &FieldValues| {
        stored.0.contains_key(key)
            || aside.0.contains_key(key)
            || find_field(&view.fields, key).is_some()
            || patch.iter().any(|(name, _)| name == key)
    };
    // incompatible stored values, moved aside if their field is written
    let mut aside = FieldValues::default();
    for (name, value) in patch.iter().cloned() {
        let Some(field) = find_field(&view.fields, &name) else {
            errors.insert(name.clone(), ValueError::UnknownField(name).to_string());
            continue;
        };
        // lists are replaced as a whole, so a list with rows holding values the client can't see
        // is moved aside as well
        if let Some(stored_value) = stored.0.get(&name)
            && (!fits(&field.field_type, stored_value)
                || hides_list_values(&field.field_type, stored_value))
        {
            let key = free_key(&format!("{name}_previous"), |key| taken(key, &aside));
            aside.0.insert(key, stored_value.clone());
        }
        let value = value.map(|mut value| {
            sanitize_html_value(field, &mut value);
            value
        });
        let FieldType::FieldGroup {
            fields: group_fields,
            ..
        } = &field.field_type
        else {
            match value {
                Some(value) => match validate_value(field, &value) {
                    Ok(()) => {
                        write.set.0.insert(name, value);
                    }
                    Err(e) => {
                        errors.insert(name, e.to_string());
                    }
                },
                None if matches!(field.field_type, FieldType::BlockEditor) => {
                    errors.insert(name, ValueError::ServerAssigned.to_string());
                }
                None => write.remove.push(name),
            }
            continue;
        };
        let mut value = value.unwrap_or_else(|| FieldValue::Group(FieldValues::default()));
        if let FieldValue::Group(group) = &mut value {
            strip_docs(group_fields, group);
        }
        if let Err(e) = validate_value(field, &value) {
            errors.insert(name, e.to_string());
            continue;
        }
        if let FieldValue::Group(group) = &mut value
            && let Some(FieldValue::Group(stored_group)) = stored.0.get(&name)
        {
            merge_stored(group_fields, group, stored_group);
        }
        match value {
            FieldValue::Group(group) if group.0.is_empty() => write.remove.push(name),
            value => {
                write.set.0.insert(name, value);
            }
        }
    }
    if errors.is_empty() {
        write.set.0.extend(aside.0);
        Ok(write)
    } else {
        Err(errors)
    }
}

/// Whether `value` (fitting a `List` field) has rows with values that don't fit the list's fields,
/// see the compatibility rule
fn hides_list_values(field_type: &FieldType, value: &FieldValue) -> bool {
    match (field_type, value) {
        (FieldType::List { fields, .. }, FieldValue::List(rows)) => rows
            .iter()
            .any(|row| compatible_values(fields, row) != *row),
        _ => false,
    }
}

/// Sanitizes the values of `Text` fields with `html` in `value` (a value of `field`, also inside
/// groups and list rows), so they can be shown as HTML, see [`sanitize_html`]
///
/// [`sanitize_html`]: crate::import::processing::sanitize_html
pub fn sanitize_html_value(field: &Field, value: &mut FieldValue) {
    match (&field.field_type, value) {
        (FieldType::Text { html: true, .. }, FieldValue::Text(text)) => {
            *text = crate::import::processing::sanitize_html(text);
        }
        (FieldType::FieldGroup { fields, .. }, FieldValue::Group(values)) => {
            sanitize_html_values(fields, values)
        }
        (FieldType::List { fields, .. }, FieldValue::List(rows)) => {
            for row in rows {
                sanitize_html_values(fields, row);
            }
        }
        _ => {}
    }
}

fn sanitize_html_values(fields: &[Field], values: &mut FieldValues) {
    for (name, value) in values.0.iter_mut() {
        if let Some(field) = find_field(fields, name) {
            sanitize_html_value(field, value);
        }
    }
}

/// The `required` fields of `view` without a value in `values` (the compatible values of a
/// section, see [`compatible_values`]) and the lists with fewer rows than their `min_rows`, with
/// the names of their surrounding groups (`group.field`). Only used for export warnings, saving
/// never requires values.
pub fn missing_required(view: &View, values: &FieldValues) -> Vec<String> {
    let mut missing = Vec::new();
    missing_in_fields(&view.fields, values, "", &mut missing);
    missing
}

fn missing_in_fields(
    fields: &[Field],
    values: &FieldValues,
    prefix: &str,
    missing_fields: &mut Vec<String>,
) {
    let unfilled = FieldValues::default();
    for field in fields {
        let value = values.0.get(&field.name);
        let too_few_rows = match (&field.field_type, value) {
            (FieldType::List { min_rows: Some(min), .. }, Some(FieldValue::List(rows))) => {
                rows.len() < *min
            }
            (FieldType::List { min_rows: Some(min), .. }, _) => *min > 0,
            _ => false,
        };
        let missing = (field.required && value.is_none_or(is_empty)) || too_few_rows;
        if missing {
            missing_fields.push(format!("{prefix}{}", field.name));
        }
        let FieldType::FieldGroup { fields, .. } = &field.field_type else {
            continue;
        };
        // a group never filled misses its required fields as well, unless it was reported itself
        let group = match value {
            Some(FieldValue::Group(group)) => group,
            None if !missing => &unfilled,
            _ => continue,
        };
        missing_in_fields(
            fields,
            group,
            &format!("{prefix}{}.", field.name),
            missing_fields,
        );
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

    /// Whether sections of `view` may be children of sections of `parent_view`
    pub fn accepts_child(&self, parent_view: &str, view: &str) -> bool {
        self.view(parent_view)
            .is_some_and(|parent| parent.addable_views.iter().any(|v| v == view))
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
    set_defaults(&view.fields, &mut values);
    for field in &view.fields {
        add_missing_doc(&view.fields, field, &mut values);
    }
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

/// Sets the `default` of checkboxes (also inside field groups) of a new section
fn set_defaults(fields: &[Field], values: &mut FieldValues) {
    for field in fields {
        match &field.field_type {
            FieldType::Checkbox { default: true } => {
                values.0.insert(field.name.clone(), FieldValue::Bool(true));
            }
            FieldType::FieldGroup { fields, .. } => {
                let mut group = FieldValues::default();
                set_defaults(fields, &mut group);
                if !group.0.is_empty() {
                    values
                        .0
                        .insert(field.name.clone(), FieldValue::Group(group));
                }
            }
            _ => {}
        }
    }
}

/// Whether the `BlockEditor` field `field` (or one inside the field group `field`) has no
/// document in `values`
fn lacks_doc(field: &Field, values: &FieldValues) -> bool {
    match (&field.field_type, values.0.get(&field.name)) {
        (FieldType::BlockEditor, Some(FieldValue::Yrs(_))) => false,
        (FieldType::BlockEditor, _) => true,
        (FieldType::FieldGroup { fields, .. }, Some(FieldValue::Group(group))) => {
            fields.iter().any(|field| lacks_doc(field, group))
        }
        (FieldType::FieldGroup { fields, .. }, _) => {
            fields.iter().any(|field| holds_docs(&field.field_type))
        }
        _ => false,
    }
}

/// Gives the `BlockEditor` field `field` (or the ones inside the field group `field`) a new yrs
/// document id if it has none. A value of another variant in the way (e.g. after a `Text` field
/// became a block editor) is moved aside to a free key `<name>_previous[_n]`, so it isn't lost
/// (see the compatibility rule) and shows up as incompatible value. Returns the keys of `values`
/// that changed. `siblings` are the fields next to `field`, whose names aren't used as keys.
fn add_missing_doc(siblings: &[Field], field: &Field, values: &mut FieldValues) -> Vec<String> {
    if !lacks_doc(field, values) {
        return vec![];
    }
    let mut changed = vec![field.name.clone()];
    let fits_type = values
        .0
        .get(&field.name)
        .is_none_or(|value| fits(&field.field_type, value));
    if !fits_type && let Some(previous) = values.0.remove(&field.name) {
        let key = free_key(&format!("{}_previous", field.name), |key| {
            values.0.contains_key(key) || find_field(siblings, key).is_some()
        });
        values.0.insert(key.clone(), previous);
        changed.push(key);
    }
    match &field.field_type {
        FieldType::BlockEditor => {
            values
                .0
                .insert(field.name.clone(), FieldValue::Yrs(Uuid::new_v4()));
        }
        FieldType::FieldGroup { fields, .. } => {
            let group = values
                .0
                .entry(field.name.clone())
                .or_insert_with(|| FieldValue::Group(FieldValues::default()));
            if let FieldValue::Group(group) = group {
                for field in fields {
                    add_missing_doc(fields, field, group);
                }
            }
        }
        _ => {}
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
    /// Top level fields of an existing section of `view` got new values: a new yrs document id,
    /// a field group containing one, or an incompatible value moved aside for one
    Fields {
        section_id: Uuid,
        view: String,
        set: FieldValues,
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
            None => fill_slot(layout, &mut tree.0, name, None, &mut changes),
        }
    }
    changes
}

/// Whether [`reconcile`] would change something, without changing `tree`
pub fn needs_reconcile(layout: &TemplateLayout, tree: &ProjectViews) -> bool {
    layout.root_views.iter().any(|name| match tree.0.get(name) {
        Some(section) => section_needs_reconcile(layout, section, &mut HashSet::new()),
        None => layout.view(name).is_some(),
    })
}

fn section_needs_reconcile<'a>(
    layout: &'a TemplateLayout,
    section: &Section,
    path: &mut HashSet<&'a str>,
) -> bool {
    let Some(view) = layout.view(&section.view) else {
        return false;
    };
    if !path.insert(view.name.as_str()) {
        return false;
    }
    let needs = view
        .fields
        .iter()
        .any(|field| lacks_doc(field, &section.values))
        || view
            .sub_views
            .iter()
            .any(|name| match section.sub_sections.get(name) {
                Some(sub_section) => section_needs_reconcile(layout, sub_section, path),
                None => layout.view(name).is_some(),
            });
    path.remove(view.name.as_str());
    needs
        || section
            .children
            .iter()
            .any(|child| section_needs_reconcile(layout, child, &mut HashSet::new()))
}

/// Instantiates the missing section of the root or sub view `name` into `slots` (the root
/// sections or the sub sections of the section `parent_id`)
fn fill_slot(
    layout: &TemplateLayout,
    slots: &mut HashMap<String, Section>,
    name: &str,
    parent_id: Option<Uuid>,
    changes: &mut Vec<Reconciled>,
) {
    if let Some(section) = instantiate(layout, name) {
        changes.push(Reconciled::Section {
            parent_id,
            slot: name.to_string(),
            section: section.clone(),
        });
        slots.insert(name.to_string(), section);
    }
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

    let changed: Vec<String> = view
        .fields
        .iter()
        .flat_map(|field| add_missing_doc(&view.fields, field, &mut section.values))
        .collect();
    if !changed.is_empty() {
        let set = changed
            .into_iter()
            .filter_map(|name| Some((name.clone(), section.values.0.get(&name)?.clone())))
            .collect();
        changes.push(Reconciled::Fields {
            section_id: section.id,
            view: section.view.clone(),
            set: FieldValues(set),
        });
    }

    for name in &view.sub_views {
        match section.sub_sections.get_mut(name) {
            Some(sub_section) => reconcile_section(layout, sub_section, path, changes),
            None => fill_slot(
                layout,
                &mut section.sub_sections,
                name,
                Some(section.id),
                changes,
            ),
        }
    }
    path.remove(view.name.as_str());

    for child in &mut section.children {
        reconcile_section(layout, child, &mut HashSet::new(), changes);
    }
}

/// Where a section sits in the tree, used to decide whether it still fits the layout
#[derive(Debug, Clone, Copy)]
pub enum Placement<'a> {
    /// Section of the root view `slot`
    Root { slot: &'a str },
    /// Section of the sub view `slot` of a section of the view `parent_view`
    Sub { parent_view: &'a str, slot: &'a str },
    /// Child of a section of the view `parent_view`
    Child { parent_view: &'a str },
}

impl<'a> Placement<'a> {
    /// The placement of a section with `slot` below a section of `parent_view` (`None` for root
    /// sections)
    pub fn of(slot: Option<&'a str>, parent_view: Option<&'a str>) -> Self {
        match (slot, parent_view) {
            (Some(slot), None) => Placement::Root { slot },
            (Some(slot), Some(parent_view)) => Placement::Sub { parent_view, slot },
            // a child without parent can't exist (only root sections have no parent)
            (None, parent_view) => Placement::Child {
                parent_view: parent_view.unwrap_or_default(),
            },
        }
    }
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
        Placement::Child { parent_view } => !layout.accepts_child(parent_view, view),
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

/// The uploaded files referenced by `old` but not by `new` (both all values of a section, also
/// the ones that don't fit the layout, which still reference their files)
pub fn removed_files(old: &FieldValues, new: &FieldValues) -> Vec<Uuid> {
    let new = collect_refs(new).files;
    collect_refs(old)
        .files
        .into_iter()
        .map(|(file, _)| file)
        .filter(|old| !new.iter().any(|(file, _)| file == old))
        .collect()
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
    /// The role the field was found by, `None` if found by its type
    pub role: Option<FieldRole>,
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
    if let Some((field_path, field)) = find_in_fields(&view.fields, &|f| f.role == Some(role)) {
        return Some(RoleField {
            sub_path: vec![],
            field_path,
            field,
            role: Some(role),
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

/// The first field in `fields` (recursively in field groups) matching `pred`, with its path
fn find_in_fields<'a>(
    fields: &'a [Field],
    pred: &dyn Fn(&Field) -> bool,
) -> Option<(Vec<String>, &'a Field)> {
    for field in fields {
        if pred(field) {
            return Some((vec![field.name.clone()], field));
        }
        if let FieldType::FieldGroup { fields, .. } = &field.field_type
            && let Some((mut path, found)) = find_in_fields(fields, pred)
        {
            path.insert(0, field.name.clone());
            return Some((path, found));
        }
    }
    None
}

/// The field with `role` of the first root view that has one, with the name of that root view.
/// Project-wide values (the project title, settings) are stored there.
pub fn root_role_field(layout: &TemplateLayout, role: FieldRole) -> Option<(&str, RoleField<'_>)> {
    layout
        .root_views
        .iter()
        .find_map(|root| Some((root.as_str(), role_field(layout, root, role)?)))
}

/// The field holding the citation style of the project: the one with the `CslStyle` role, else
/// the first `CslStyle` field of the root views (also in field groups, not in sub views)
pub fn csl_style_field(layout: &TemplateLayout) -> Option<(&str, RoleField<'_>)> {
    root_role_field(layout, FieldRole::CslStyle).or_else(|| {
        layout.root_views.iter().find_map(|root| {
            let (field_path, field) = find_in_fields(&layout.view(root)?.fields, &|field| {
                matches!(field.field_type, FieldType::CslStyle)
            })?;
            Some((
                root.as_str(),
                RoleField {
                    sub_path: vec![],
                    field_path,
                    field,
                    role: None,
                },
            ))
        })
    })
}

/// The value of the `Title` role of the section, else the label or name of its view
pub fn section_title(layout: &TemplateLayout, section: &Section) -> String {
    let title = role_field(layout, &section.view, FieldRole::Title).and_then(|field| {
        match field.get(section) {
            Some(FieldValue::Text(text)) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        }
    });
    title.unwrap_or_else(|| match layout.view(&section.view) {
        Some(view) => view.label.clone().unwrap_or_else(|| view.name.clone()),
        // without its view the title field is unknown, a text value named like it is taken
        None => match section.values.0.get("title") {
            Some(FieldValue::Text(text)) if !text.trim().is_empty() => text.clone(),
            _ => section.view.clone(),
        },
    })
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
        self.get_in(&self.section(section)?.values)
    }

    /// Like [`Self::get`], in the `values` of the section holding the field
    pub fn get_in<'v>(&self, values: &'v FieldValues) -> Option<&'v FieldValue> {
        self.stored_in(values)
            .filter(|value| fits(&self.field.field_type, value))
    }

    /// The value stored for the field in the `values` of the section holding it, whether it fits
    /// the field or not
    pub fn stored_in<'v>(&self, values: &'v FieldValues) -> Option<&'v FieldValue> {
        let (last, groups) = self.field_path.split_last()?;
        let mut values = values;
        for group in groups {
            match values.0.get(group)? {
                FieldValue::Group(group_values) => values = group_values,
                _ => return None,
            }
        }
        values.0.get(last)
    }

    /// Sets the field's value in `section`, creating surrounding groups. The value is converted
    /// to what the field holds (see [`FieldRole::coerce`]), HTML of `html` text fields is
    /// sanitized. Returns the id of the changed section and the changed top level field with its
    /// new value, or `None` if the value doesn't fit the field, or the section or a group holding
    /// an incompatible value is in the way.
    pub fn set(
        &self,
        section: &mut Section,
        value: FieldValue,
    ) -> Option<(Uuid, String, FieldValue)> {
        let target = self.section_mut(section)?;
        let (top, top_value) = self.set_in(&mut target.values, value)?;
        Some((target.id, top, top_value))
    }

    /// Like [`Self::set`], in the `values` of the section holding the field
    pub fn set_in(
        &self,
        values: &mut FieldValues,
        value: FieldValue,
    ) -> Option<(String, FieldValue)> {
        let mut value = match self.role {
            Some(role) => role.coerce(&self.field.field_type, value)?,
            None => value,
        };
        if !fits(&self.field.field_type, &value) {
            return None;
        }
        sanitize_html_value(self.field, &mut value);
        let (last, groups) = self.field_path.split_last()?;
        let top = self.field_path[0].clone();
        let all = values;
        let mut values = &mut *all;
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
        let top_value = all.0.get(&top)?.clone();
        Some((top, top_value))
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
            Err(ValueError::WrongType {
                expected: FieldValueKind::Text
            })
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
            Err(ValueError::WrongType {
                expected: FieldValueKind::Int
            })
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
                expected: FieldValueKind::Choices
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
                    error: Box::new(ValueError::WrongType {
                        expected: FieldValueKind::Int
                    })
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
        assert!(!needs_reconcile(&old, &tree));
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
        assert!(needs_reconcile(&new, &tree));
        let changes = reconcile(&new, &mut tree);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert!(changes.iter().any(|change| matches!(
            change,
            Reconciled::Section { parent_id: Some(id), slot, .. } if *id == book_id && slot == "back"
        )));
        assert!(changes.iter().any(|change| matches!(
            change,
            Reconciled::Fields { set, .. } if matches!(set.0.get("notes"), Some(FieldValue::Yrs(_)))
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
    fn client_values_keep_documents_and_hidden_group_values() {
        let view: View = serde_json::from_value(json!({"name": "v", "fields": [
            {"name": "t", "type": "text"},
            {"name": "editor", "type": "block_editor"},
            {"name": "g", "type": "field_group", "fields": [
                {"name": "text", "type": "text"},
                {"name": "flag", "type": "checkbox"},
                {"name": "doc", "type": "block_editor"}
            ]}
        ]}))
        .unwrap();
        assert!(holds_docs(&view.fields[2].field_type));
        let doc = Uuid::new_v4();
        let stored: FieldValues = serde_json::from_value(json!({
            "g": {"type": "group", "value": {
                "doc": {"type": "yrs", "value": doc},
                "text": {"type": "text", "value": "old"},
                // not shown to the client: a removed field and one of another type
                "removed": {"type": "text", "value": "kept"},
                "flag": {"type": "text", "value": "kept too"}
            }}
        }))
        .unwrap();
        let sent = |json: serde_json::Value| -> Vec<(String, Option<FieldValue>)> {
            serde_json::from_value::<HashMap<String, Option<FieldValue>>>(json)
                .unwrap()
                .into_iter()
                .collect()
        };

        let write = apply_client_values(
            &view,
            &stored,
            sent(json!({"g": {"type": "group", "value": {
                "text": {"type": "text", "value": "new"},
                "doc": {"type": "yrs", "value": Uuid::new_v4()}
            }}})),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&write.set.0["g"]).unwrap(),
            json!({"type": "group", "value": {
                "text": {"type": "text", "value": "new"},
                "doc": {"type": "yrs", "value": doc},
                "removed": {"type": "text", "value": "kept"},
                "flag": {"type": "text", "value": "kept too"}
            }})
        );

        // removing the group keeps the document and the hidden values
        let write = apply_client_values(&view, &stored, sent(json!({"g": null}))).unwrap();
        let FieldValue::Group(group) = &write.set.0["g"] else {
            panic!("group expected")
        };
        assert_eq!(group.0.len(), 3);
        assert!(!group.0.contains_key("text"));

        // documents can't be set or removed, invalid values are reported by field
        let errors = apply_client_values(
            &view,
            &stored,
            sent(json!({
                "editor": null,
                "t": {"type": "int", "value": 1},
                "nope": {"type": "text", "value": "x"}
            })),
        )
        .unwrap_err();
        assert_eq!(
            errors.keys().collect::<Vec<_>>(),
            vec!["editor", "nope", "t"]
        );
    }

    #[test]
    fn block_editors_replacing_other_fields_get_a_document() {
        let layout = layout(json!({
            "root_views": ["book"],
            "views": [{"name": "book", "fields": [{"name": "body", "type": "block_editor"}]}]
        }));
        let mut tree = ProjectViews::default();
        reconcile(&layout, &mut tree);
        let book = tree.0.get_mut("book").unwrap();
        // the field was a text field before
        book.values
            .0
            .insert("body".into(), FieldValue::Text("old".into()));
        book.values
            .0
            .insert("body_previous".into(), FieldValue::Int(1));

        assert!(needs_reconcile(&layout, &tree));
        let changes = reconcile(&layout, &mut tree);
        let book = &tree.0["book"];
        assert!(matches!(book.values.0["body"], FieldValue::Yrs(_)));
        assert_eq!(
            book.values.0["body_previous_2"],
            FieldValue::Text("old".into())
        );
        assert!(matches!(
            &changes[..],
            [Reconciled::Fields { set, .. }] if set.0.len() == 2
        ));
        let view = layout.view("book").unwrap();
        assert_eq!(split_values(&view.fields, book.values.clone()).1.0.len(), 2);
        assert!(!needs_reconcile(&layout, &tree));
    }

    #[test]
    fn reports_missing_required_fields() {
        let layout = nested_layout();
        let view = layout.view("book").unwrap();
        let mut book = instantiate(&layout, "book").unwrap();
        assert_eq!(missing_required(view, &book.values), vec!["title"]);
        book.values
            .0
            .insert("title".into(), FieldValue::Text("  ".into()));
        assert_eq!(missing_required(view, &book.values).len(), 1);
        book.values
            .0
            .insert("title".into(), FieldValue::Text("Book".into()));
        assert!(missing_required(view, &book.values).is_empty());
    }

    #[test]
    fn reports_missing_required_fields_of_unfilled_groups() {
        let view: View = serde_json::from_value(serde_json::json!({
            "name": "book",
            "fields": [
                {"name": "publisher", "type": "field_group", "fields": [
                    {"name": "name", "type": "text", "required": true}
                ]},
                {"name": "series", "type": "field_group", "required": true, "fields": [
                    {"name": "name", "type": "text", "required": true}
                ]}
            ]
        }))
        .unwrap();
        // a required group missing itself is reported once, not with its fields
        assert_eq!(
            missing_required(&view, &FieldValues::default()),
            vec!["publisher.name", "series"]
        );
    }

    #[test]
    fn reports_lists_with_too_few_rows() {
        let view: View = serde_json::from_value(serde_json::json!({
            "name": "book",
            "fields": [
                {"name": "links", "type": "list", "min_rows": 2, "fields": [
                    {"name": "url", "type": "url"}
                ]}
            ]
        }))
        .unwrap();
        let row = |url: &str| {
            FieldValues(
                [("url".to_string(), FieldValue::Text(url.to_string()))]
                    .into_iter()
                    .collect(),
            )
        };
        let with_rows = |rows: Vec<FieldValues>| {
            FieldValues(
                [("links".to_string(), FieldValue::List(rows))]
                    .into_iter()
                    .collect(),
            )
        };
        assert_eq!(missing_required(&view, &FieldValues::default()), vec!["links"]);
        assert_eq!(missing_required(&view, &with_rows(vec![row("a")])), vec!["links"]);
        assert!(missing_required(&view, &with_rows(vec![row("a"), row("b")])).is_empty());
    }
}
