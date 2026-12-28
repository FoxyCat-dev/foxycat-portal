//! Compatibility AppChooser backend (`SPEC-PORTAL-001` FR-PORTAL-007).
//!
//! Current `xdg-desktop-portal` frontends route the public OpenURI portal
//! through their AppChooser backend interface. FoxyCat still launches URIs
//! through its OpenURI backend directly; this minimal chooser keeps OpenURI
//! available to the real frontend without depending on another desktop's
//! portal implementation. It selects the requested/default handler from the
//! frontend-provided choices list.

use std::collections::HashMap;

use tracing::warn;
use zbus::{
    interface,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

use crate::portal::{option_string, validate_client_fields, validate_request_handle};

pub const APP_CHOOSER_INTERFACE: &str = "org.freedesktop.impl.portal.AppChooser";
const MAX_CHOICES: usize = 1024;
const MAX_APP_ID_LEN: usize = 1024;
const MAX_OPTION_LEN: usize = 8192;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AppChooserOptions {
    pub last_choice: Option<String>,
    pub activation_token: Option<String>,
}

fn validate_choice_id(choice: &str) -> Result<(), String> {
    if choice.is_empty()
        || choice.len() > MAX_APP_ID_LEN
        || choice.chars().any(char::is_control)
        || choice.contains('/')
    {
        return Err("invalid application choice id".to_owned());
    }
    Ok(())
}

pub fn parse_app_chooser_options(
    options: &HashMap<String, OwnedValue>,
) -> Result<AppChooserOptions, String> {
    let mut parsed = AppChooserOptions::default();
    for (key, value) in options {
        match key.as_str() {
            "last_choice" => {
                let choice = option_string(value)?;
                validate_choice_id(&choice)?;
                parsed.last_choice = Some(choice);
            }
            "activation_token" => {
                let token = option_string(value)?;
                if token.len() > MAX_OPTION_LEN || token.chars().any(char::is_control) {
                    return Err("activation_token is invalid or too long".to_owned());
                }
                if !token.is_empty() {
                    parsed.activation_token = Some(token);
                }
            }
            "modal" => {
                let _ = bool::try_from(value).map_err(|_| "modal must be a boolean".to_owned())?;
            }
            "content_type" | "uri" | "filename" => {
                let text = option_string(value)?;
                if text.len() > MAX_OPTION_LEN || text.chars().any(char::is_control) {
                    return Err(format!("AppChooser option {key:?} is invalid or too long"));
                }
            }
            other => return Err(format!("unknown AppChooser option {other:?}")),
        }
    }
    Ok(parsed)
}

/// Selects the last-used handler when it is still offered, else the first
/// valid offered application id.
pub fn select_choice(choices: &[String], options: &AppChooserOptions) -> Option<String> {
    let valid: Vec<&String> = choices
        .iter()
        .filter(|choice| validate_choice_id(choice).is_ok())
        .collect();
    if let Some(last) = &options.last_choice
        && valid.contains(&last)
    {
        return Some(last.clone());
    }
    valid.first().map(|choice| (*choice).clone())
}

fn validate_choices(choices: &[String]) -> Result<(), String> {
    if choices.len() > MAX_CHOICES {
        return Err("too many application choices".to_owned());
    }
    for choice in choices {
        validate_choice_id(choice)?;
    }
    Ok(())
}

#[derive(Debug, Default)]
pub struct AppChooserPortal;

#[interface(name = "org.freedesktop.impl.portal.AppChooser")]
impl AppChooserPortal {
    #[zbus(out_args("response", "results"))]
    #[allow(clippy::too_many_arguments)]
    async fn choose_application(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        choices: Vec<String>,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        if let Err(message) = validate_request_handle(&handle) {
            warn!(diagnostic = %message, "AppChooser request rejected");
            return (2, HashMap::new());
        }
        if let Err(message) = validate_client_fields(&app_id, &parent_window) {
            warn!(diagnostic = %message, "AppChooser request rejected");
            return (2, HashMap::new());
        }
        if let Err(message) = validate_choices(&choices) {
            warn!(diagnostic = %message, "AppChooser request rejected");
            return (2, HashMap::new());
        }
        let parsed = match parse_app_chooser_options(&options) {
            Ok(parsed) => parsed,
            Err(message) => {
                warn!(diagnostic = %message, "AppChooser request rejected");
                return (2, HashMap::new());
            }
        };
        let Some(choice) = select_choice(&choices, &parsed) else {
            return (1, HashMap::new());
        };
        let mut results = HashMap::new();
        match OwnedValue::try_from(Value::from(choice)) {
            Ok(value) => {
                results.insert("choice".to_owned(), value);
            }
            Err(_) => return (2, HashMap::new()),
        }
        if let Some(token) = parsed.activation_token
            && let Ok(value) = OwnedValue::try_from(Value::from(token))
        {
            results.insert("activation_token".to_owned(), value);
        }
        (0, results)
    }

    async fn update_choices(&self, _handle: OwnedObjectPath, _choices: Vec<String>) {
        // The minimal chooser resolves lazily from the offered list; refreshes
        // can be ignored because the frontend passes the final list to
        // ChooseApplication.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ov(value: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).unwrap()
    }

    /// REQ: FR-PORTAL-002, FR-PORTAL-007 — AppChooser options validate and
    /// selection prefers the last choice when still offered.
    #[test]
    fn options_and_choice_selection() {
        let mut options = HashMap::new();
        options.insert("last_choice".to_owned(), ov("firefox"));
        options.insert("modal".to_owned(), ov(true));
        options.insert("content_type".to_owned(), ov("x-scheme-handler/https"));
        options.insert("uri".to_owned(), ov("https://example.org"));
        options.insert("filename".to_owned(), ov(""));
        options.insert("activation_token".to_owned(), ov("tok"));
        let parsed = parse_app_chooser_options(&options).unwrap();
        assert_eq!(parsed.last_choice.as_deref(), Some("firefox"));
        assert_eq!(parsed.activation_token.as_deref(), Some("tok"));

        let choices = vec!["chromium".to_owned(), "firefox".to_owned()];
        assert_eq!(select_choice(&choices, &parsed).as_deref(), Some("firefox"));
        let other = AppChooserOptions {
            last_choice: Some("removed".to_owned()),
            activation_token: None,
        };
        assert_eq!(select_choice(&choices, &other).as_deref(), Some("chromium"));
        assert_eq!(select_choice(&[], &other), None);
        assert!(select_choice(&["bad/id".to_owned()], &other).is_none());

        let mut unknown = HashMap::new();
        unknown.insert("bogus".to_owned(), ov(true));
        assert!(parse_app_chooser_options(&unknown).is_err());

        let mut wrong = HashMap::new();
        wrong.insert("modal".to_owned(), ov("yes"));
        assert!(parse_app_chooser_options(&wrong).is_err());
        assert!(validate_choices(&["bad/id".to_owned()]).is_err());
    }
}
