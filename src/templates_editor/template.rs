use crate::storage::project_storage::current::PersonUuidOrString;
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use language::Language;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use uuid::Uuid;
use vb_exchange::export_formats::ExportFormat;
use vb_exchange::projects::Keyword;

/// New v2 templates allowing the template creator to define which fields are shown in the editor
#[derive(Serialize, Deserialize)]
pub struct TemplateData {
    pub name: String,
    pub description: String,
    pub export_formats: HashMap<String, ExportFormat>,
    /// Stored separately from the other fields (`project_templates.layout`), which have their own
    /// columns
    #[serde(flatten)]
    pub layout: TemplateLayout,
}

/// The views of a [`TemplateData`]: everything that defines the structure of its projects
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateLayout {
    /// `name`s of the views on the top level of a project. Each of them exists exactly once per
    /// project and is created together with the project, so they can't be used as `sub_views` or
    /// `addable_views`. The order is the order in the editor.
    pub root_views: Vec<String>,
    pub views: Vec<View>,
}

/// Type of section. A project consists of one [`Section`] per root view, repeatable content
/// (e.g. chapters) is stored as children of a section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct View {
    /// Unique identifier of the view, referenced by `root_views`, `sub_views` and `addable_views`
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// May be empty, e.g. for views only grouping their `sub_views` in the menu
    #[serde(default)]
    pub fields: Vec<Field>,
    /// `name`s of fixed sub views (nested menus). Like `root_views`, each of them exists exactly
    /// once per section and is created together with it. The order is the order in the editor.
    #[serde(default)]
    pub sub_views: Vec<String>,
    /// `name`s of the views the user may add as children (0..n, e.g. chapters)
    #[serde(default)]
    pub addable_views: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Field must have a value
    #[serde(default)]
    pub required: bool,
    /// Width in percent (1..=100) of the surrounding row, full width if unset.
    /// Consecutive fields share a row as long as their widths fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u8>,
    /// Meaning of the field, used by imports to know where to put the imported metadata.
    /// Each role may be used at most once per view including its (transitive) `sub_views`, and not
    /// inside a `List`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<FieldRole>,
    #[serde(flatten)]
    pub field_type: FieldType,
}

/// Roles needed to keep all metadata of the WordPress import
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldRole {
    /// `Text`
    Title,
    /// `Text`
    Subtitle,
    /// `Persons` with `multiple`
    Authors,
    /// `Url` or `Text`
    WebUrl,
    /// `Text`
    Doi,
    /// `Text`
    Copyright,
    /// `Date` or `DateTime`
    Published,
    /// `DateTime`
    LastModified,
    /// `LanguageSelect`
    Language,
    /// `BlockEditor`
    Content,
    /// `Text`, the slug of the WordPress post
    WpSlug,
    /// `GndTag` with `multiple` and `allow_non_gnd`, or `Select` with `multiple` and `allow_other`
    /// (imported tags are stored as [`ChoiceValue::Other`])
    WpTags,
    /// `LanguageSelect` without `multiple`, the language of the citations in exports
    CitationLanguage,
    /// `CslStyle`, the citation style of exports
    CslStyle,
    /// `Checkbox`, whether exports have a table of contents
    TableOfContents,
    /// `List` with the `Text` fields [`CUSTOM_FIELD_KEY`] and [`CUSTOM_FIELD_VALUE`]: metadata
    /// without a field of its own, e.g. values of fields removed from the layout
    CustomFields,
}

/// Fields of a row of the field with the [`FieldRole::CustomFields`] role
pub const CUSTOM_FIELD_KEY: &str = "key";
pub const CUSTOM_FIELD_VALUE: &str = "value";

impl FieldRole {
    /// Whether a field of type `field_type` can hold the values imported for this role
    pub fn accepts(&self, field_type: &FieldType) -> bool {
        match self {
            FieldRole::Title
            | FieldRole::Subtitle
            | FieldRole::Doi
            | FieldRole::Copyright
            | FieldRole::WpSlug => matches!(field_type, FieldType::Text { .. }),
            FieldRole::Authors => matches!(field_type, FieldType::Persons { multiple: true }),
            FieldRole::WebUrl => matches!(field_type, FieldType::Url | FieldType::Text { .. }),
            FieldRole::Published => matches!(field_type, FieldType::Date | FieldType::DateTime),
            FieldRole::LastModified => matches!(field_type, FieldType::DateTime),
            FieldRole::Language => matches!(field_type, FieldType::LanguageSelect { .. }),
            FieldRole::Content => matches!(field_type, FieldType::BlockEditor),
            FieldRole::WpTags => matches!(
                field_type,
                FieldType::GndTag {
                    multiple: true,
                    allow_non_gnd: true,
                    ..
                } | FieldType::Select {
                    multiple: true,
                    allow_other: true,
                    ..
                }
            ),
            FieldRole::CitationLanguage => {
                matches!(field_type, FieldType::LanguageSelect { multiple: false })
            }
            FieldRole::CslStyle => matches!(field_type, FieldType::CslStyle),
            FieldRole::TableOfContents => matches!(field_type, FieldType::Checkbox { .. }),
            FieldRole::CustomFields => match field_type {
                FieldType::List { fields, .. } => {
                    [CUSTOM_FIELD_KEY, CUSTOM_FIELD_VALUE].iter().all(|name| {
                        fields.iter().any(|field| {
                            field.name == *name
                                && matches!(field.field_type, FieldType::Text { .. })
                        })
                    })
                }
                _ => false,
            },
        }
    }

    /// Converts a value set through this role (e.g. by an import) to the variant a field of type
    /// `field_type` holds, `None` if the field can't hold it
    pub fn coerce(&self, field_type: &FieldType, value: FieldValue) -> Option<FieldValue> {
        if !self.accepts(field_type) {
            return None;
        }
        let value = match (field_type, value) {
            (FieldType::DateTime, FieldValue::Date(date)) => {
                FieldValue::DateTime(date.and_hms_opt(0, 0, 0)?)
            }
            (FieldType::Date, FieldValue::DateTime(date_time)) => {
                FieldValue::Date(date_time.date())
            }
            (FieldType::Select { multiple: true, .. }, FieldValue::GndTags(tags)) => {
                FieldValue::Choices(
                    tags.into_iter()
                        .map(|tag| ChoiceValue::Other { text: tag.title })
                        .collect(),
                )
            }
            (
                FieldType::LanguageSelect { multiple: false },
                FieldValue::Languages(mut languages),
            ) => {
                languages.truncate(1);
                FieldValue::Languages(languages)
            }
            (_, value) => value,
        };
        (FieldValueKind::of_type(field_type) == Some(FieldValueKind::from(&value))).then_some(value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldType {
    /// Display only, has no value and therefore can't be `required`
    Label,
    /// Value: text, HTML if `html` is set
    Text {
        #[serde(default)]
        html: bool,
        /// Height of the input, at least 1
        #[serde(default = "default_lines")]
        lines: usize,
    },
    /// Value: int, or float if `floating` is set. Without `floating`, `min`, `max` and `step` must
    /// be integers
    Number {
        #[serde(default)]
        floating: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<f64>,
        /// Show as slider, requires `min` and `max`
        #[serde(default)]
        slider: bool,
    },
    /// Value: date
    Date,
    /// Value: date and time without time zone
    DateTime,
    /// Value: time without time zone
    Time,
    /// Value: text
    Email,
    /// Value: text
    Telephone,
    /// Value: text
    Url,
    /// Value: text, hex color (`#rrggbb`)
    Color,
    /// Value: bool
    Checkbox {
        /// Value of the field in new sections (added in the editor, imported, ...)
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        default: bool,
    },
    /// Value: the selected option, or free text if `allow_other` is set
    Radio {
        options: Vec<SelectOption>,
        #[serde(default)]
        allow_other: bool,
    },
    /// Value: id of the yrs document
    BlockEditor,
    /// Dropdown. Value: the selected option, or an array of them (0..n) if `multiple` is set.
    /// Free text instead of an option if `allow_other` is set
    Select {
        options: Vec<SelectOption>,
        #[serde(default)]
        allow_other: bool,
        #[serde(default)]
        multiple: bool,
    },
    /// Value: a single file or an array of files if `multiple` is set
    Upload {
        #[serde(default)]
        kind: UploadKind,
        #[serde(default)]
        multiple: bool,
    },
    /// Fields shown together, `fields` must not be empty. Value: the values for `fields`
    FieldGroup {
        fields: Vec<Field>,
        /// The editor shows the group as a container that can be collapsed, with the field's
        /// label as header
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        collapsible: bool,
        /// A `collapsible` group starts collapsed
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        collapsed: bool,
    },
    /// Value: array of rows, each row consisting of the values for `fields`. `fields` must not be
    /// empty
    List {
        fields: Vec<Field>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_rows: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_rows: Option<usize>,
    },
    /// Value: persons (reference or free-form name), at most one unless `multiple` is set
    Persons {
        #[serde(default)]
        multiple: bool,
    },
    /// Value: languages, at most one unless `multiple` is set
    LanguageSelect {
        #[serde(default)]
        multiple: bool,
    },
    /// Value: name of one of the available CSL styles
    CslStyle,
    /// Dewey Decimal Classification. Value: class notation, e.g. `342`
    Ddc,
    /// Value: GND entries, or free text if `allow_non_gnd` is set. At most one unless `multiple`
    /// is set
    GndTag {
        #[serde(default)]
        multiple: bool,
        #[serde(default)]
        allow_non_gnd: bool,
        /// Restricts the GND search to these entity types, all types if empty
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        entity_types: Vec<GndEntityType>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadKind {
    #[default]
    Image,
}

/// Top level entity types of the GND as used by lobid
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GndEntityType {
    Person,
    CorporateBody,
    ConferenceOrEvent,
    PlaceOrGeographicName,
    SubjectHeading,
    Work,
    Family,
}

impl GndEntityType {
    /// The name of the type in lobid
    pub fn lobid_name(&self) -> &'static str {
        match self {
            GndEntityType::Person => "Person",
            GndEntityType::CorporateBody => "CorporateBody",
            GndEntityType::ConferenceOrEvent => "ConferenceOrEvent",
            GndEntityType::PlaceOrGeographicName => "PlaceOrGeographicName",
            GndEntityType::SubjectHeading => "SubjectHeading",
            GndEntityType::Work => "Work",
            GndEntityType::Family => "Family",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectOption {
    /// Unique within the field, stored as the value
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

fn default_lines() -> usize {
    1
}

/// Error in the definition of a [`TemplateLayout`]
#[derive(Debug, Clone, PartialEq)]
pub enum TemplateError {
    /// A project needs at least one root view to hold its content
    NoRootViews,
    DuplicateView(String),
    /// A view is listed more than once in the same `root_views`, `sub_views` or `addable_views`
    DuplicateViewReference {
        referenced_by: Option<String>,
        view: String,
    },
    /// A view references a view that does not exist
    UnknownView {
        referenced_by: Option<String>,
        view: String,
    },
    /// A root view is used as sub view or addable view of another view
    RootViewReferenced {
        referenced_by: String,
        view: String,
    },
    /// The view is (indirectly) its own sub view
    SubViewCycle(String),
    /// Field names must be unique within a view, field group or list
    DuplicateField {
        view: String,
        field: String,
    },
    /// Field names must not be empty or contain `.`, which separates the names in the paths of
    /// references (see `values::collect_refs`)
    InvalidFieldName {
        view: String,
        field: String,
    },
    InvalidWidth {
        view: String,
        field: String,
    },
    /// A slider requires `min` and `max`
    SliderWithoutRange {
        view: String,
        field: String,
    },
    InvalidNumberRange {
        view: String,
        field: String,
    },
    /// `min`, `max` or `step` of a number field without `floating` is not an integer
    FractionalNumber {
        view: String,
        field: String,
    },
    InvalidRowRange {
        view: String,
        field: String,
    },
    NoOptions {
        view: String,
        field: String,
    },
    DuplicateOption {
        view: String,
        field: String,
        option: String,
    },
    /// A `Label` has no value and therefore can't be required
    RequiredWithoutValue {
        view: String,
        field: String,
    },
    /// A text field needs at least one line
    InvalidLines {
        view: String,
        field: String,
    },
    /// A `FieldGroup` or `List` has no fields
    NoFields {
        view: String,
        field: String,
    },
    /// The field type can't hold the values of the role
    RoleTypeMismatch {
        view: String,
        field: String,
    },
    /// The role is already used in the view or one of its (transitive) sub views
    DuplicateRole {
        view: String,
        field: String,
    },
    /// Roles can't be used inside a `List`
    RoleInList {
        view: String,
        field: String,
    },
    /// The name of a field on the top level of a view is one of [`RESERVED_FIELD_NAMES`]
    ReservedFieldName {
        view: String,
        field: String,
    },
    /// A `BlockEditor` can't be used inside a `List`, its document is created with the section
    BlockEditorInList {
        view: String,
        field: String,
    },
}

/// Keys the export context and the editor API put next to the values of a section, so the fields
/// on the top level of a view can't use them as names
pub const RESERVED_FIELD_NAMES: [&str; 5] = ["id", "view", "sub", "children", "orphaned"];

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TemplateError::NoRootViews => write!(f, "the template needs at least one root view"),
            TemplateError::DuplicateView(view) => {
                write!(f, "view `{view}` is defined more than once")
            }
            TemplateError::DuplicateViewReference {
                referenced_by: Some(by),
                view,
            } => write!(f, "view `{by}` references view `{view}` more than once"),
            TemplateError::DuplicateViewReference {
                referenced_by: None,
                view,
            } => write!(f, "root view `{view}` is listed more than once"),
            TemplateError::UnknownView {
                referenced_by: Some(by),
                view,
            } => write!(f, "view `{by}` references unknown view `{view}`"),
            TemplateError::UnknownView {
                referenced_by: None,
                view,
            } => write!(f, "root view `{view}` does not exist"),
            TemplateError::RootViewReferenced {
                referenced_by,
                view,
            } => write!(
                f,
                "root view `{view}` can't be used by view `{referenced_by}`"
            ),
            TemplateError::SubViewCycle(view) => write!(f, "view `{view}` is its own sub view"),
            TemplateError::DuplicateField { view, field } => write!(
                f,
                "field `{field}` in view `{view}` is defined more than once"
            ),
            TemplateError::InvalidFieldName { view, field } => write!(
                f,
                "name of field `{field}` in view `{view}` must not be empty or contain `.`"
            ),
            TemplateError::InvalidWidth { view, field } => write!(
                f,
                "width of field `{field}` in view `{view}` must be between 1 and 100"
            ),
            TemplateError::SliderWithoutRange { view, field } => {
                write!(f, "slider `{field}` in view `{view}` requires min and max")
            }
            TemplateError::InvalidNumberRange { view, field } => write!(
                f,
                "number field `{field}` in view `{view}` has min > max or step <= 0"
            ),
            TemplateError::FractionalNumber { view, field } => write!(
                f,
                "number field `{field}` in view `{view}` stores integers, so min, max and step must be integers"
            ),
            TemplateError::InvalidRowRange { view, field } => write!(
                f,
                "list `{field}` in view `{view}` has min_rows > max_rows or max_rows = 0"
            ),
            TemplateError::NoOptions { view, field } => {
                write!(f, "field `{field}` in view `{view}` has no options")
            }
            TemplateError::DuplicateOption {
                view,
                field,
                option,
            } => write!(
                f,
                "option `{option}` of field `{field}` in view `{view}` is defined more than once"
            ),
            TemplateError::RequiredWithoutValue { view, field } => write!(
                f,
                "label `{field}` in view `{view}` has no value and can't be required"
            ),
            TemplateError::InvalidLines { view, field } => write!(
                f,
                "text field `{field}` in view `{view}` needs at least one line"
            ),
            TemplateError::NoFields { view, field } => {
                write!(f, "field `{field}` in view `{view}` has no fields")
            }
            TemplateError::RoleTypeMismatch { view, field } => write!(
                f,
                "type of field `{field}` in view `{view}` doesn't fit its role"
            ),
            TemplateError::DuplicateRole { view, field } => write!(
                f,
                "role of field `{field}` in view `{view}` is already used by another field in the view or its sub views"
            ),
            TemplateError::RoleInList { view, field } => write!(
                f,
                "field `{field}` in view `{view}` can't have a role inside a list"
            ),
            TemplateError::ReservedFieldName { view, field } => write!(
                f,
                "field name `{field}` in view `{view}` is reserved ({})",
                RESERVED_FIELD_NAMES.join(", ")
            ),
            TemplateError::BlockEditorInList { view, field } => write!(
                f,
                "block editor `{field}` in view `{view}` can't be used inside a list"
            ),
        }
    }
}

impl std::error::Error for TemplateError {}

/// The errors as one message
pub fn describe_errors(errors: &[TemplateError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

impl TemplateLayout {
    /// Checks the constraints that can't be expressed by the types, e.g. that referenced views exist
    pub fn validate(&self) -> Result<(), Vec<TemplateError>> {
        let mut errors = Vec::new();
        if self.root_views.is_empty() {
            errors.push(TemplateError::NoRootViews);
        }

        let mut views = HashMap::new();
        for view in &self.views {
            if views.insert(view.name.as_str(), view).is_some() {
                errors.push(TemplateError::DuplicateView(view.name.clone()));
            }
        }

        check_view_references(None, &self.root_views, &mut errors);
        for name in &self.root_views {
            if !views.contains_key(name.as_str()) {
                errors.push(TemplateError::UnknownView {
                    referenced_by: None,
                    view: name.clone(),
                });
            }
        }

        let mut roles = HashMap::new();
        for view in &self.views {
            check_view_references(Some(&view.name), &view.sub_views, &mut errors);
            check_view_references(Some(&view.name), &view.addable_views, &mut errors);
            for name in view.sub_views.iter().chain(&view.addable_views) {
                if !views.contains_key(name.as_str()) {
                    errors.push(TemplateError::UnknownView {
                        referenced_by: Some(view.name.clone()),
                        view: name.clone(),
                    });
                }
                let error = TemplateError::RootViewReferenced {
                    referenced_by: view.name.clone(),
                    view: name.clone(),
                };
                if self.root_views.contains(name) && !errors.contains(&error) {
                    errors.push(error);
                }
            }
            if sub_views_contain(&views, view, &view.name, &mut HashSet::new()) {
                errors.push(TemplateError::SubViewCycle(view.name.clone()));
            }
            for field in &view.fields {
                if RESERVED_FIELD_NAMES.contains(&field.name.as_str()) {
                    errors.push(TemplateError::ReservedFieldName {
                        view: view.name.clone(),
                        field: field.name.clone(),
                    });
                }
            }
            let mut view_roles = Vec::new();
            validate_fields(&view.name, &view.fields, Some(&mut view_roles), &mut errors);
            roles.insert(view.name.as_str(), view_roles);
        }

        // A section is created together with the sections of its sub views, so a role must be
        // unique across the view and all of its (transitive) sub views
        for view in &self.views {
            check_sub_view_roles(
                &views,
                &roles,
                view,
                &mut HashSet::new(),
                &mut HashSet::new(),
                &mut errors,
            );
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Reports roles of `view` already in `used`. Sub views reachable on several paths are created
/// once per path, so only views on the current `path` are skipped (to stop at cycles).
fn check_sub_view_roles<'a>(
    views: &HashMap<&str, &'a View>,
    roles: &HashMap<&str, Vec<(FieldRole, String)>>,
    view: &'a View,
    used: &mut HashSet<FieldRole>,
    path: &mut HashSet<&'a str>,
    errors: &mut Vec<TemplateError>,
) {
    if !path.insert(view.name.as_str()) {
        return;
    }
    for (role, field) in roles.get(view.name.as_str()).into_iter().flatten() {
        let error = TemplateError::DuplicateRole {
            view: view.name.clone(),
            field: field.clone(),
        };
        if !used.insert(*role) && !errors.contains(&error) {
            errors.push(error);
        }
    }
    for name in &view.sub_views {
        if let Some(sub_view) = views.get(name.as_str()) {
            check_sub_view_roles(views, roles, sub_view, used, path, errors);
        }
    }
    path.remove(view.name.as_str());
}

/// Reports views listed more than once in `names`
fn check_view_references(
    referenced_by: Option<&String>,
    names: &[String],
    errors: &mut Vec<TemplateError>,
) {
    let mut seen = HashSet::new();
    for name in names {
        let error = TemplateError::DuplicateViewReference {
            referenced_by: referenced_by.cloned(),
            view: name.clone(),
        };
        if !seen.insert(name.as_str()) && !errors.contains(&error) {
            errors.push(error);
        }
    }
}

/// Whether `target` is reachable from the `sub_views` of `view`
fn sub_views_contain<'a>(
    views: &HashMap<&str, &'a View>,
    view: &'a View,
    target: &str,
    visited: &mut HashSet<&'a str>,
) -> bool {
    view.sub_views.iter().any(|name| {
        if name == target {
            return true;
        }
        match views.get(name.as_str()) {
            Some(sub_view) if visited.insert(sub_view.name.as_str()) => {
                sub_views_contain(views, sub_view, target, visited)
            }
            _ => false,
        }
    })
}

/// `roles` collects the roles used in the view with the name of their field, `None` inside a `List`
fn validate_fields(
    view: &str,
    fields: &[Field],
    mut roles: Option<&mut Vec<(FieldRole, String)>>,
    errors: &mut Vec<TemplateError>,
) {
    let mut names = HashSet::new();
    for field in fields {
        let err =
            |make: fn(String, String) -> TemplateError| make(view.to_string(), field.name.clone());

        if !names.insert(field.name.as_str()) {
            errors.push(err(|view, field| TemplateError::DuplicateField {
                view,
                field,
            }));
        }
        if field.name.is_empty() || field.name.contains('.') {
            errors.push(err(|view, field| TemplateError::InvalidFieldName {
                view,
                field,
            }));
        }
        if matches!(field.width, Some(width) if width == 0 || width > 100) {
            errors.push(err(|view, field| TemplateError::InvalidWidth {
                view,
                field,
            }));
        }
        if let Some(role) = field.role {
            if !role.accepts(&field.field_type) {
                errors.push(err(|view, field| TemplateError::RoleTypeMismatch {
                    view,
                    field,
                }));
            }
            match roles.as_deref_mut() {
                Some(roles) => roles.push((role, field.name.clone())),
                None => errors.push(err(|view, field| TemplateError::RoleInList { view, field })),
            }
        }

        if roles.is_none() && matches!(field.field_type, FieldType::BlockEditor) {
            errors.push(err(|view, field| TemplateError::BlockEditorInList {
                view,
                field,
            }));
        }

        if field.required && matches!(field.field_type, FieldType::Label) {
            errors.push(err(|view, field| TemplateError::RequiredWithoutValue {
                view,
                field,
            }));
        }

        match &field.field_type {
            FieldType::Text { lines, .. } if *lines == 0 => {
                errors.push(err(|view, field| TemplateError::InvalidLines {
                    view,
                    field,
                }));
            }
            FieldType::Number {
                floating,
                min,
                max,
                step,
                slider,
            } => {
                if *slider && (min.is_none() || max.is_none()) {
                    errors.push(err(|view, field| TemplateError::SliderWithoutRange {
                        view,
                        field,
                    }));
                }
                if matches!((min, max), (Some(min), Some(max)) if min > max)
                    || matches!(step, Some(step) if *step <= 0.0)
                {
                    errors.push(err(|view, field| TemplateError::InvalidNumberRange {
                        view,
                        field,
                    }));
                }
                if !floating
                    && [min, max, step]
                        .into_iter()
                        .flatten()
                        .any(|value| value.fract() != 0.0)
                {
                    errors.push(err(|view, field| TemplateError::FractionalNumber {
                        view,
                        field,
                    }));
                }
            }
            FieldType::Radio {
                options,
                allow_other,
            }
            | FieldType::Select {
                options,
                allow_other,
                ..
            } => {
                if options.is_empty() && !allow_other {
                    errors.push(err(|view, field| TemplateError::NoOptions { view, field }));
                }
                let mut names = HashSet::new();
                for option in options {
                    let error = TemplateError::DuplicateOption {
                        view: view.to_string(),
                        field: field.name.clone(),
                        option: option.name.clone(),
                    };
                    if !names.insert(option.name.as_str()) && !errors.contains(&error) {
                        errors.push(error);
                    }
                }
            }
            FieldType::FieldGroup { fields, .. } => {
                if fields.is_empty() {
                    errors.push(err(|view, field| TemplateError::NoFields { view, field }));
                }
                validate_fields(view, fields, roles.as_deref_mut(), errors)
            }
            FieldType::List {
                fields,
                min_rows,
                max_rows,
            } => {
                if fields.is_empty() {
                    errors.push(err(|view, field| TemplateError::NoFields { view, field }));
                }
                if max_rows == &Some(0)
                    || matches!((min_rows, max_rows), (Some(min), Some(max)) if min > max)
                {
                    errors.push(err(|view, field| TemplateError::InvalidRowRange {
                        view,
                        field,
                    }));
                }
                validate_fields(view, fields, None, errors);
            }
            _ => {}
        }
    }
}

/// Content of a project using a v2 template: the section of each root view, keyed by view `name`
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectViews(pub HashMap<String, Section>);

/// Instance of a [`View`] in a project
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Section {
    pub id: Uuid,
    /// `name` of the view this section is an instance of
    pub view: String,
    #[serde(default)]
    pub values: FieldValues,
    /// Sections of the view's `sub_views`, keyed by view `name`
    #[serde(default)]
    pub sub_sections: HashMap<String, Section>,
    /// Sections added by the user (instances of `addable_views`) in display order
    #[serde(default)]
    pub children: Vec<Section>,
}

/// Values entered for a section, field group or list row.
/// Keyed by field name. Fields without a value (e.g. `Label` or not yet filled) are missing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FieldValues(pub HashMap<String, FieldValue>);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, strum::EnumDiscriminants)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
#[strum_discriminants(
    name(FieldValueKind),
    derive(strum::IntoStaticStr),
    strum(serialize_all = "snake_case")
)]
pub enum FieldValue {
    /// `Text` (regardless of `html`), `Email`, `Telephone`, `Url` and `Color`
    Text(String),
    /// `Number` without `floating`
    Int(i64),
    /// `Number` with `floating`
    Float(f64),
    /// `Date`
    Date(NaiveDate),
    /// `DateTime`
    DateTime(NaiveDateTime),
    /// `Time`
    Time(NaiveTime),
    /// `Checkbox`
    Bool(bool),
    /// `Radio` and `Select` without `multiple`
    Choice(ChoiceValue),
    /// `Select` with `multiple`
    Choices(Vec<ChoiceValue>),
    /// `BlockEditor`: id of the yrs document, its binary state is stored like section contents
    Yrs(Uuid),
    /// `Upload`: at most one entry unless `multiple` is set
    Files(Vec<UploadedFile>),
    /// `FieldGroup`
    Group(FieldValues),
    /// `List`: one entry per row
    List(Vec<FieldValues>),
    /// `Persons`: in display order
    Persons(Vec<PersonUuidOrString>),
    /// `LanguageSelect`
    Languages(Vec<Language>),
    /// `CslStyle`: name of the selected style
    CslStyle(String),
    /// `Ddc`: class notation
    Ddc(String),
    /// `GndTag`: in display order. `title` is the preferred name at the time of selection, so
    /// exports don't depend on lobid. `gnd` is a [`vb_exchange::projects::IdentifierType::GND`]
    /// identifier with the GND id (e.g. `4027833-3`) as value, `None` for free text (only allowed
    /// if `allow_non_gnd` is set)
    GndTags(Vec<Keyword>),
}

impl FieldValueKind {
    /// The kind of value a field of type `field_type` holds, `None` for fields without a value
    pub fn of_type(field_type: &FieldType) -> Option<Self> {
        Some(match field_type {
            FieldType::Label => return None,
            FieldType::Text { .. }
            | FieldType::Email
            | FieldType::Telephone
            | FieldType::Url
            | FieldType::Color => FieldValueKind::Text,
            FieldType::Number {
                floating: false, ..
            } => FieldValueKind::Int,
            FieldType::Number { floating: true, .. } => FieldValueKind::Float,
            FieldType::Date => FieldValueKind::Date,
            FieldType::DateTime => FieldValueKind::DateTime,
            FieldType::Time => FieldValueKind::Time,
            FieldType::Checkbox { .. } => FieldValueKind::Bool,
            FieldType::Radio { .. }
            | FieldType::Select {
                multiple: false, ..
            } => FieldValueKind::Choice,
            FieldType::Select { multiple: true, .. } => FieldValueKind::Choices,
            FieldType::BlockEditor => FieldValueKind::Yrs,
            FieldType::Upload { .. } => FieldValueKind::Files,
            FieldType::FieldGroup { .. } => FieldValueKind::Group,
            FieldType::List { .. } => FieldValueKind::List,
            FieldType::Persons { .. } => FieldValueKind::Persons,
            FieldType::LanguageSelect { .. } => FieldValueKind::Languages,
            FieldType::CslStyle => FieldValueKind::CslStyle,
            FieldType::Ddc => FieldValueKind::Ddc,
            FieldType::GndTag { .. } => FieldValueKind::GndTags,
        })
    }
}

impl fmt::Display for FieldValueKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.into())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UploadedFile {
    /// Name of the stored file in the project's upload directory
    pub id: Uuid,
    /// Original filename as uploaded by the user
    pub filename: String,
}

/// Value of a `Radio` or `Select`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChoiceValue {
    /// One of the field's options
    Selected { name: String },
    /// Free text, only allowed if `allow_other` is set
    Other { text: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(views: serde_json::Value) -> TemplateData {
        serde_json::from_value(serde_json::json!({
            "name": "t", "description": "", "export_formats": {},
            "root_views": ["root"], "views": views,
        }))
        .unwrap()
    }

    #[test]
    fn parses_and_validates_nested_fields() {
        let template = template(serde_json::json!([{
            "name": "root",
            "sub_views": ["meta"],
            "addable_views": ["chapter"],
        }, {
            "name": "meta",
            "fields": [
                {"name": "title", "type": "text", "html": true, "width": 50, "role": "title"},
                {"name": "count", "type": "number", "min": 0, "max": 10, "step": 1, "slider": true},
                {"name": "keywords", "type": "gnd_tag", "multiple": true, "entity_types": ["subject_heading"]},
                {"name": "editors", "type": "list", "max_rows": 3, "fields": [
                    {"name": "name", "type": "field_group", "fields": [
                        {"name": "first", "type": "text", "width": 50},
                        {"name": "last", "type": "text", "width": 50},
                    ]},
                    {"name": "mail", "type": "email"},
                ]},
                {"name": "cover", "type": "upload"},
                {"name": "license", "type": "select", "allow_other": true, "options": [{"name": "cc0"}]},
                {"name": "ddc", "type": "ddc"},
                {"name": "wp", "type": "field_group", "fields": [
                    {"name": "slug", "type": "text", "role": "wp_slug"},
                    {"name": "tags", "type": "gnd_tag", "multiple": true, "allow_non_gnd": true, "role": "wp_tags"},
                ]},
            ],
        }, {
            "name": "chapter",
        }]));
        assert_eq!(template.layout.validate(), Ok(()));
        let cover = &template.layout.views[1].fields[4];
        assert!(matches!(
            cover.field_type,
            FieldType::Upload {
                kind: UploadKind::Image,
                multiple: false
            }
        ));
        let license = &template.layout.views[1].fields[5];
        assert!(matches!(
            license.field_type,
            FieldType::Select {
                allow_other: true,
                multiple: false,
                ..
            }
        ));
    }

    #[test]
    fn detects_invalid_definitions() {
        let template = template(serde_json::json!([{
            "name": "root",
            "sub_views": ["a", "missing"],
            "fields": [
                {"name": "x", "type": "text", "width": 0, "role": "title"},
                {"name": "x", "type": "number", "slider": true},
                {"name": "l", "type": "list", "min_rows": 2, "max_rows": 1, "fields": [
                    {"name": "doi", "type": "text", "role": "doi"},
                ]},
                {"name": "g", "type": "field_group", "fields": [
                    {"name": "title", "type": "text", "role": "title"},
                ]},
                {"name": "authors", "type": "persons", "role": "authors"},
                {"name": "co.authors", "type": "persons"},
            ],
        }, {
            "name": "a",
            "sub_views": ["root"],
        }]));
        let errors = template.layout.validate().unwrap_err();
        let view = || "root".to_string();
        let field = |name: &str| name.to_string();
        for expected in [
            TemplateError::UnknownView {
                referenced_by: Some(view()),
                view: "missing".to_string(),
            },
            TemplateError::SubViewCycle(view()),
            TemplateError::SubViewCycle("a".to_string()),
            TemplateError::RootViewReferenced {
                referenced_by: "a".to_string(),
                view: view(),
            },
            TemplateError::InvalidWidth {
                view: view(),
                field: field("x"),
            },
            TemplateError::DuplicateField {
                view: view(),
                field: field("x"),
            },
            TemplateError::SliderWithoutRange {
                view: view(),
                field: field("x"),
            },
            TemplateError::InvalidRowRange {
                view: view(),
                field: field("l"),
            },
            TemplateError::RoleInList {
                view: view(),
                field: field("doi"),
            },
            TemplateError::DuplicateRole {
                view: view(),
                field: field("title"),
            },
            TemplateError::RoleTypeMismatch {
                view: view(),
                field: field("authors"),
            },
            TemplateError::InvalidFieldName {
                view: view(),
                field: field("co.authors"),
            },
        ] {
            assert!(
                errors.contains(&expected),
                "missing {expected:?} in {errors:?}"
            );
        }
        assert_eq!(errors.len(), 12);
    }

    #[test]
    fn detects_unsatisfiable_definitions() {
        let template = template(serde_json::json!([{
            "name": "root",
            "sub_views": ["meta", "meta"],
            "addable_views": ["chapter"],
            "fields": [
                {"name": "label", "type": "label", "required": true},
                {"name": "text", "type": "text", "lines": 0, "role": "title"},
                {"name": "int", "type": "number", "min": 0.5, "step": 1},
                {"name": "float", "type": "number", "floating": true, "min": 0.5, "step": 0.1},
                {"name": "select", "type": "select", "options": [{"name": "a"}, {"name": "a"}, {"name": "b"}]},
                {"name": "group", "type": "field_group", "fields": []},
                {"name": "list", "type": "list", "fields": []},
                {"name": "children", "type": "text"},
                {"name": "rows", "type": "list", "fields": [
                    {"name": "id", "type": "text"},
                    {"name": "editor", "type": "block_editor"},
                ]},
            ],
        }, {
            "name": "meta",
            "fields": [{"name": "title", "type": "text", "role": "title"}],
        }, {
            "name": "chapter",
            "addable_views": ["root"],
            "fields": [{"name": "title", "type": "text", "role": "title"}],
        }]));
        let errors = template.layout.validate().unwrap_err();
        let view = || "root".to_string();
        let field = |name: &str| name.to_string();
        for expected in [
            TemplateError::DuplicateViewReference {
                referenced_by: Some(view()),
                view: "meta".to_string(),
            },
            TemplateError::RootViewReferenced {
                referenced_by: "chapter".to_string(),
                view: view(),
            },
            TemplateError::RequiredWithoutValue {
                view: view(),
                field: field("label"),
            },
            TemplateError::InvalidLines {
                view: view(),
                field: field("text"),
            },
            TemplateError::FractionalNumber {
                view: view(),
                field: field("int"),
            },
            TemplateError::DuplicateOption {
                view: view(),
                field: field("select"),
                option: "a".to_string(),
            },
            TemplateError::NoFields {
                view: view(),
                field: field("group"),
            },
            TemplateError::NoFields {
                view: view(),
                field: field("list"),
            },
            TemplateError::ReservedFieldName {
                view: view(),
                field: field("children"),
            },
            TemplateError::BlockEditorInList {
                view: view(),
                field: field("editor"),
            },
            TemplateError::DuplicateRole {
                view: "meta".to_string(),
                field: field("title"),
            },
        ] {
            assert!(
                errors.contains(&expected),
                "missing {expected:?} in {errors:?}"
            );
        }
        assert_eq!(errors.len(), 11, "{errors:?}");
    }

    #[test]
    fn parses_values() {
        let section: Section = serde_json::from_value(serde_json::json!({
            "id": Uuid::nil(), "view": "group",
        }))
        .unwrap();
        assert!(section.values.0.is_empty());

        let values: FieldValues = serde_json::from_value(serde_json::json!({
            "license": {"type": "choice", "value": {"type": "other", "text": "cc0"}},
            "tags": {"type": "choices", "value": [{"type": "selected", "name": "cc0"}]},
            "keywords": {"type": "gnd_tags", "value": [{"title": "Verfassung", "gnd": null}]},
        }))
        .unwrap();
        assert_eq!(
            values.0["license"],
            FieldValue::Choice(ChoiceValue::Other {
                text: "cc0".to_string()
            })
        );
        assert_eq!(
            values.0["tags"],
            FieldValue::Choices(vec![ChoiceValue::Selected {
                name: "cc0".to_string()
            }])
        );
        let FieldValue::GndTags(keywords) = &values.0["keywords"] else {
            panic!("{values:?}")
        };
        assert_eq!(keywords.len(), 1);
        assert!(keywords[0].gnd.is_none());

        let value: FieldValue = serde_json::from_value(serde_json::json!({"type": "gnd_tags", "value": [{
            "title": "Verfassung", "gnd": {"name": "GND", "value": "4062801-0", "identifier_type": "GND"},
        }]})).unwrap();
        let FieldValue::GndTags(keywords) = value else {
            panic!("{value:?}")
        };
        let gnd = keywords[0].gnd.as_ref().unwrap();
        assert_eq!(
            (gnd.identifier_type.clone(), gnd.value.as_str()),
            (vb_exchange::projects::IdentifierType::GND, "4062801-0")
        );
    }

    #[test]
    fn detects_duplicate_roles_in_sub_views_reachable_twice() {
        let template = template(serde_json::json!([
            {"name": "root", "sub_views": ["a", "b"]},
            {"name": "a", "sub_views": ["c"]},
            {"name": "b", "sub_views": ["c"]},
            {"name": "c", "fields": [{"name": "title", "type": "text", "role": "title"}]},
        ]));
        assert_eq!(
            template.layout.validate(),
            Err(vec![TemplateError::DuplicateRole {
                view: "c".to_string(),
                field: "title".to_string()
            }])
        );
    }
}
