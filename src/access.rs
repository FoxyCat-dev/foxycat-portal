//! Access dialog backend domain logic (`SPEC-PORTAL-001` FR-PORTAL-009).
//!
//! Validates `AccessDialog` arguments/options and provides the pure dialog
//! model and response mapping. Grant maps to portal response 0; deny/Escape
//! maps to response 1, matching the backend's deny/grant semantics.

use std::collections::HashMap;

use zbus::zvariant::OwnedValue;

use crate::choices::{
    ChoiceGroup, choices_result_value, initial_selection, parse_optional_choices,
};
use crate::locale::{DialogStrings, Locale};

pub const ACCESS_INTERFACE: &str = "org.freedesktop.impl.portal.Access";
pub const MAX_ACCESS_TITLE_BYTES: usize = 8192;
pub const MAX_ACCESS_BODY_BYTES: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessOptions {
    pub modal: bool,
    pub deny_label: Option<String>,
    pub grant_label: Option<String>,
    pub icon: Option<String>,
    pub choices_requested: bool,
    pub choices: Vec<ChoiceGroup>,
}

fn label_string(value: &OwnedValue, key: &str) -> Result<String, String> {
    let label =
        <&str>::try_from(value).map_err(|_| format!("Access option {key:?} must be a string"))?;
    if label.len() > 512 {
        return Err(format!("Access option {key:?} is too long"));
    }
    Ok(label.to_owned())
}

/// Parses and validates AccessDialog options. Unknown options are rejected;
/// invalid choices entries are normalized/ignored gracefully.
pub fn parse_access_options(
    options: &HashMap<String, OwnedValue>,
) -> Result<AccessOptions, String> {
    let mut parsed = AccessOptions {
        modal: true,
        deny_label: None,
        grant_label: None,
        icon: None,
        choices_requested: false,
        choices: Vec::new(),
    };
    for (key, value) in options {
        match key.as_str() {
            "modal" => {
                parsed.modal =
                    bool::try_from(value).map_err(|_| "modal must be a boolean".to_owned())?;
            }
            "deny_label" => {
                let label = label_string(value, "deny_label")?;
                if !label.is_empty() {
                    parsed.deny_label = Some(label);
                }
            }
            "grant_label" => {
                let label = label_string(value, "grant_label")?;
                if !label.is_empty() {
                    parsed.grant_label = Some(label);
                }
            }
            "icon" => {
                let icon = label_string(value, "icon")?;
                if !icon.is_empty() && !icon.chars().any(char::is_control) {
                    parsed.icon = Some(icon);
                }
            }
            "choices" => {
                let (requested, choices) = parse_optional_choices(options);
                parsed.choices_requested = requested;
                parsed.choices = choices;
            }
            other => return Err(format!("unknown Access option {other:?}")),
        }
    }
    Ok(parsed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessDialogSpec {
    pub title: String,
    pub subtitle: String,
    pub body: String,
    pub options: AccessOptions,
}

#[derive(Debug, Clone)]
pub struct AccessDialogModel {
    pub title: String,
    pub subtitle: String,
    pub body: String,
    pub deny_label: String,
    pub grant_label: String,
    pub icon: Option<String>,
    pub choices: Vec<ChoiceGroup>,
    pub choices_requested: bool,
    pub selected_choices: HashMap<String, String>,
    pub locale: Locale,
    pub strings: DialogStrings,
    pub focus_grant: bool,
    pub scroll_offset: f32,
}

impl AccessDialogModel {
    pub fn new(spec: AccessDialogSpec, locale: Locale) -> Self {
        let strings = DialogStrings::for_locale(locale);
        let title = if spec.title.is_empty() {
            strings.access_default_title.to_owned()
        } else {
            spec.title
        };
        let subtitle = if spec.subtitle.is_empty() {
            strings.access_default_subtitle.to_owned()
        } else {
            spec.subtitle
        };
        let deny_label = spec
            .options
            .deny_label
            .clone()
            .unwrap_or_else(|| strings.deny.to_owned());
        let grant_label = spec
            .options
            .grant_label
            .clone()
            .unwrap_or_else(|| strings.grant.to_owned());
        let selected_choices = initial_selection(&spec.options.choices);
        Self {
            title,
            subtitle,
            body: spec.body,
            deny_label,
            grant_label,
            icon: spec.options.icon,
            choices: spec.options.choices,
            choices_requested: spec.options.choices_requested,
            selected_choices,
            locale,
            strings,
            focus_grant: true,
            scroll_offset: 0.0,
        }
    }

    pub fn i18n_strings(&self) -> &DialogStrings {
        &self.strings
    }

    pub fn toggle_focus(&mut self, _reverse: bool) {
        self.focus_grant = !self.focus_grant;
    }

    pub fn set_choice(&mut self, id: &str, value: String) {
        if self.choices.iter().any(|group| group.id == id) {
            self.selected_choices.insert(id.to_owned(), value);
        }
    }
}

/// Maps a grant/deny decision to the portal response and results dictionary.
/// Grant = response 0, deny/Escape/close = response 1; custom choices results
/// are included for both decisions.
pub fn access_result(
    model: &AccessDialogModel,
    granted: bool,
) -> Result<(u32, HashMap<String, OwnedValue>), String> {
    let response = if granted { 0 } else { 1 };
    let mut results = HashMap::new();
    let choices = choices_result_value(&model.choices, &model.selected_choices)?;
    results.insert("choices".to_owned(), choices);
    Ok((response, results))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::Value;

    fn ov(value: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).unwrap()
    }

    /// REQ: FR-PORTAL-009 — options parse labels/icon/choices and reject
    /// malformed or unknown options.
    #[test]
    fn parses_access_options_and_labels() {
        let mut options = HashMap::new();
        options.insert("modal".to_owned(), ov(false));
        options.insert("deny_label".to_owned(), ov("No thanks"));
        options.insert("grant_label".to_owned(), ov("Allow"));
        options.insert("icon".to_owned(), ov("dialog-question"));
        let parsed = parse_access_options(&options).unwrap();
        assert!(!parsed.modal);
        assert_eq!(parsed.deny_label.as_deref(), Some("No thanks"));
        assert_eq!(parsed.grant_label.as_deref(), Some("Allow"));
        assert_eq!(parsed.icon.as_deref(), Some("dialog-question"));
        assert!(parsed.choices.is_empty());

        let mut empty_labels = HashMap::new();
        empty_labels.insert("deny_label".to_owned(), ov(""));
        empty_labels.insert("grant_label".to_owned(), ov(""));
        let parsed = parse_access_options(&empty_labels).unwrap();
        assert_eq!(parsed.deny_label, None);
        assert_eq!(parsed.grant_label, None);

        let mut bad_bool = HashMap::new();
        bad_bool.insert("modal".to_owned(), ov("yes"));
        assert!(parse_access_options(&bad_bool).is_err());

        let mut bad_type = HashMap::new();
        bad_type.insert("grant_label".to_owned(), ov(true));
        assert!(parse_access_options(&bad_type).is_err());

        let mut unknown = HashMap::new();
        unknown.insert("bogus".to_owned(), ov(true));
        assert!(parse_access_options(&unknown).is_err());
    }

    /// REQ: FR-PORTAL-009, FR-PORTAL-010 — missing labels fall back to
    /// localized catalog defaults while provided strings remain verbatim.
    #[test]
    fn model_applies_localized_label_defaults() {
        let spec = AccessDialogSpec {
            title: "Use microphone?".to_owned(),
            subtitle: "App wants access".to_owned(),
            body: "line\n".repeat(100),
            options: AccessOptions {
                modal: true,
                deny_label: None,
                grant_label: None,
                icon: None,
                choices_requested: true,
                choices: Vec::new(),
            },
        };
        let en = AccessDialogModel::new(spec.clone(), Locale::En);
        assert_eq!(en.title, "Use microphone?");
        assert_eq!(en.subtitle, "App wants access");
        assert_eq!(en.deny_label, DialogStrings::for_locale(Locale::En).deny);
        assert_eq!(en.grant_label, DialogStrings::for_locale(Locale::En).grant);
        assert_eq!(en.body.lines().count(), 100);

        let ja = AccessDialogModel::new(spec, Locale::Ja);
        assert_eq!(ja.deny_label, DialogStrings::for_locale(Locale::Ja).deny);
        assert_eq!(ja.grant_label, DialogStrings::for_locale(Locale::Ja).grant);

        let custom = AccessDialogModel::new(
            AccessDialogSpec {
                title: String::new(),
                subtitle: String::new(),
                body: String::new(),
                options: AccessOptions {
                    modal: true,
                    deny_label: Some("Block".to_owned()),
                    grant_label: Some("OK".to_owned()),
                    icon: Some("dialog-question".to_owned()),
                    choices_requested: false,
                    choices: Vec::new(),
                },
            },
            Locale::En,
        );
        assert_eq!(
            custom.title,
            DialogStrings::for_locale(Locale::En).access_default_title
        );
        assert_eq!(custom.deny_label, "Block");
        assert_eq!(custom.grant_label, "OK");
    }

    /// REQ: FR-PORTAL-009 — grant maps to response 0, deny/Escape maps to
    /// response 1, and selected custom choices are returned as a(ss).
    #[test]
    fn grant_deny_response_mapping_and_keyboard_focus_toggle() {
        let spec = AccessDialogSpec {
            title: "Permission".to_owned(),
            subtitle: String::new(),
            body: String::new(),
            options: AccessOptions {
                modal: true,
                deny_label: None,
                grant_label: None,
                icon: None,
                choices_requested: true,
                choices: Vec::new(),
            },
        };
        let mut model = AccessDialogModel::new(spec, Locale::En);
        let (response, results) = access_result(&model, true).unwrap();
        assert_eq!(response, 0);
        let Value::Array(array) = &*results["choices"] else {
            panic!("choices result must be an array");
        };
        assert!(array.inner().is_empty());

        let (response, _) = access_result(&model, false).unwrap();
        assert_eq!(response, 1, "Escape/deny is portal response 1");

        assert!(model.focus_grant);
        model.toggle_focus(false);
        assert!(!model.focus_grant);
        model.toggle_focus(true);
        assert!(model.focus_grant);
    }
}
