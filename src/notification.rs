//! Notification portal backend (`SPEC-PORTAL-001` FR-PORTAL-015).
//!
//! Forwards `AddNotification` / `RemoveNotification` calls from
//! xdg-desktop-portal to the session's `org.freedesktop.Notifications`
//! service and keeps an in-memory portal-id to desktop-id mapping.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use zbus::{
    Connection, interface,
    zvariant::{OwnedValue, Value},
};

pub const NOTIFICATION_INTERFACE: &str = "org.freedesktop.impl.portal.Notification";
pub const DESKTOP_NOTIFICATIONS_SERVICE: &str = "org.freedesktop.Notifications";
pub const DESKTOP_NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
pub const DESKTOP_NOTIFICATIONS_INTERFACE: &str = "org.freedesktop.Notifications";
pub const NOTIFICATION_VERSION: u32 = 2;
const MAX_ID_LEN: usize = 1024;
const MAX_TEXT_LEN: usize = 65_536;
const MAX_ICON_LEN: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNotification {
    pub title: String,
    pub body: String,
    pub icon: Option<String>,
    pub urgency: u8,
}

fn string_field(
    notification: &HashMap<String, OwnedValue>,
    key: &str,
    max_len: usize,
) -> Result<Option<String>, String> {
    let Some(value) = notification.get(key) else {
        return Ok(None);
    };
    let text = <&str>::try_from(value)
        .map_err(|_| format!("notification field {key:?} must be a string"))?;
    if text.len() > max_len {
        return Err(format!("notification field {key:?} is too long"));
    }
    Ok(Some(text.to_owned()))
}

fn clean_icon_name(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > MAX_ICON_LEN || name.chars().any(char::is_control) {
        None
    } else {
        Some(name.to_owned())
    }
}

fn extract_themed_icon(value: &Value<'_>) -> Option<String> {
    match value {
        Value::Str(name) => clean_icon_name(name.as_str()),
        Value::Array(array) => array.iter().find_map(|item| match item {
            Value::Str(name) => clean_icon_name(name.as_str()),
            _ => None,
        }),
        Value::Value(inner) => extract_themed_icon(inner),
        _ => None,
    }
}

fn extract_icon_name(value: &OwnedValue) -> Option<String> {
    match &**value {
        Value::Str(name) => clean_icon_name(name.as_str()),
        Value::Value(inner) => extract_themed_icon(inner),
        Value::Structure(structure) => {
            let fields = structure.fields();
            let Value::Str(kind) = fields.first()? else {
                return None;
            };
            if kind.as_str() != "themed" {
                return None;
            }
            extract_themed_icon(fields.get(1)?)
        }
        _ => None,
    }
}

fn urgency_for_priority(priority: Option<&str>) -> u8 {
    match priority {
        Some("low") => 0,
        Some("high" | "urgent") => 2,
        Some("normal") | None => 1,
        Some(_) => 1,
    }
}

/// Extracts the supported notification fields. Unsupported portal fields and
/// raw icon serializations are ignored gracefully.
pub fn parse_notification(
    notification: &HashMap<String, OwnedValue>,
) -> Result<ParsedNotification, String> {
    let title = string_field(notification, "title", MAX_TEXT_LEN)?.unwrap_or_default();
    let body = string_field(notification, "body", MAX_TEXT_LEN)?.unwrap_or_default();
    let priority = string_field(notification, "priority", 32)?;
    let icon = notification.get("icon").and_then(extract_icon_name);
    Ok(ParsedNotification {
        title,
        body,
        icon,
        urgency: urgency_for_priority(priority.as_deref()),
    })
}

fn validate_mapping_key(app_id: &str, id: &str) -> Result<(), String> {
    if app_id.len() > MAX_ID_LEN || id.len() > MAX_ID_LEN {
        return Err("notification app_id or id is too long".to_owned());
    }
    Ok(())
}

type NotificationKey = (String, String);

#[derive(Debug, Default)]
pub struct NotificationPortal {
    mappings: Arc<Mutex<HashMap<NotificationKey, u32>>>,
}

impl NotificationPortal {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_mappings(&self) -> std::sync::MutexGuard<'_, HashMap<NotificationKey, u32>> {
        self.mappings.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[interface(name = "org.freedesktop.impl.portal.Notification")]
impl NotificationPortal {
    /// Forwards a notification to `org.freedesktop.Notifications`. Re-adding
    /// the same portal ID replaces the previous desktop notification.
    async fn add_notification(
        &self,
        app_id: String,
        id: String,
        notification: HashMap<String, OwnedValue>,
        #[zbus(connection)] connection: &Connection,
    ) -> zbus::fdo::Result<()> {
        validate_mapping_key(&app_id, &id).map_err(zbus::fdo::Error::InvalidArgs)?;
        let parsed = parse_notification(&notification).map_err(zbus::fdo::Error::InvalidArgs)?;
        let key = (app_id.clone(), id);
        let replaces_id = self.lock_mappings().get(&key).copied().unwrap_or(0);
        let app_name = if app_id.is_empty() {
            "FoxyCat"
        } else {
            app_id.as_str()
        };
        let app_icon = parsed.icon.as_deref().unwrap_or("");
        let mut hints: HashMap<String, OwnedValue> = HashMap::new();
        hints.insert(
            "urgency".to_owned(),
            OwnedValue::try_from(Value::from(parsed.urgency)).map_err(|_| {
                zbus::fdo::Error::Failed("failed to encode notification hints".to_owned())
            })?,
        );
        let reply = connection
            .call_method(
                Some(DESKTOP_NOTIFICATIONS_SERVICE),
                DESKTOP_NOTIFICATIONS_PATH,
                Some(DESKTOP_NOTIFICATIONS_INTERFACE),
                "Notify",
                &(
                    app_name,
                    replaces_id,
                    app_icon,
                    parsed.title.as_str(),
                    parsed.body.as_str(),
                    Vec::<String>::new(),
                    hints,
                    -1i32,
                ),
            )
            .await
            .map_err(|_| {
                tracing::warn!("desktop notification service call failed");
                zbus::fdo::Error::Failed("desktop notification service unavailable".to_owned())
            })?;
        let desktop_id = reply.body().deserialize::<u32>().map_err(|_| {
            zbus::fdo::Error::Failed("invalid desktop notification reply".to_owned())
        })?;
        self.lock_mappings().insert(key, desktop_id);
        Ok(())
    }

    /// Closes the mapped desktop notification and forgets it. Unknown IDs are
    /// a no-op success.
    async fn remove_notification(
        &self,
        app_id: String,
        id: String,
        #[zbus(connection)] connection: &Connection,
    ) -> zbus::fdo::Result<()> {
        validate_mapping_key(&app_id, &id).map_err(zbus::fdo::Error::InvalidArgs)?;
        let key = (app_id, id);
        let Some(desktop_id) = self.lock_mappings().remove(&key) else {
            return Ok(());
        };
        connection
            .call_method(
                Some(DESKTOP_NOTIFICATIONS_SERVICE),
                DESKTOP_NOTIFICATIONS_PATH,
                Some(DESKTOP_NOTIFICATIONS_INTERFACE),
                "CloseNotification",
                &(desktop_id,),
            )
            .await
            .map_err(|_| {
                tracing::warn!("desktop notification close failed");
                zbus::fdo::Error::Failed("desktop notification service unavailable".to_owned())
            })?;
        Ok(())
    }

    #[zbus(property(emits_changed_signal = "false"), name = "SupportedOptions")]
    fn supported_options(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    #[zbus(property(emits_changed_signal = "false"), name = "version")]
    fn version(&self) -> u32 {
        NOTIFICATION_VERSION
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::StructureBuilder;

    fn option(value: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).unwrap()
    }

    fn themed_structure(first_payload: Value<'static>) -> OwnedValue {
        let structure = StructureBuilder::new()
            .append_field(Value::from("themed"))
            .append_field(Value::Value(Box::new(first_payload)))
            .build()
            .unwrap();
        OwnedValue::try_from(Value::Structure(structure)).unwrap()
    }

    /// REQ: FR-PORTAL-015 — supported fields map verbatim and unsupported
    /// fields are ignored.
    #[test]
    fn parses_notification_fields_and_priority() {
        let mut raw = HashMap::new();
        raw.insert("title".to_owned(), option("Build finished"));
        raw.insert("body".to_owned(), option("All tests passed <ok>"));
        raw.insert("priority".to_owned(), option("urgent"));
        raw.insert("icon".to_owned(), option("dialog-information"));
        raw.insert("buttons".to_owned(), option("ignored"));
        raw.insert("default-action".to_owned(), option("ignored"));
        let parsed = parse_notification(&raw).unwrap();
        assert_eq!(parsed.title, "Build finished");
        assert_eq!(parsed.body, "All tests passed <ok>");
        assert_eq!(parsed.icon.as_deref(), Some("dialog-information"));
        assert_eq!(parsed.urgency, 2);

        for (priority, urgency) in [
            ("low", 0),
            ("normal", 1),
            ("high", 2),
            ("urgent", 2),
            ("unexpected", 1),
        ] {
            let mut raw = HashMap::new();
            raw.insert("priority".to_owned(), option(priority));
            assert_eq!(parse_notification(&raw).unwrap().urgency, urgency);
        }

        let parsed = parse_notification(&HashMap::new()).unwrap();
        assert_eq!(parsed.title, "");
        assert_eq!(parsed.body, "");
        assert_eq!(parsed.icon, None);
        assert_eq!(parsed.urgency, 1);
    }

    /// REQ: FR-PORTAL-015 — themed icon structures are parsed while raw
    /// bytes/file-descriptor icon variants are ignored.
    #[test]
    fn parses_themed_icon_and_ignores_raw_icons() {
        let mut array = HashMap::new();
        let icon = themed_structure(Value::from(vec![
            "first-theme".to_owned(),
            "second-theme".to_owned(),
        ]));
        array.insert("icon".to_owned(), icon);
        assert_eq!(
            parse_notification(&array).unwrap().icon.as_deref(),
            Some("first-theme")
        );

        let mut single = HashMap::new();
        single.insert(
            "icon".to_owned(),
            themed_structure(Value::from("only-theme")),
        );
        assert_eq!(
            parse_notification(&single).unwrap().icon.as_deref(),
            Some("only-theme")
        );

        let bytes_icon = StructureBuilder::new()
            .append_field(Value::from("bytes"))
            .append_field(Value::from(vec![1u8, 2, 3]))
            .build()
            .unwrap();
        let mut ignored = HashMap::new();
        ignored.insert(
            "icon".to_owned(),
            OwnedValue::try_from(Value::Structure(bytes_icon)).unwrap(),
        );
        assert_eq!(parse_notification(&ignored).unwrap().icon, None);
    }

    /// REQ: FR-PORTAL-012, FR-PORTAL-015 — known fields must have the right
    /// types and oversized identifiers are rejected.
    #[test]
    fn rejects_malformed_notification_fields() {
        let mut raw = HashMap::new();
        raw.insert("title".to_owned(), option(true));
        assert!(parse_notification(&raw).is_err());

        let mut raw = HashMap::new();
        raw.insert("priority".to_owned(), option(3u32));
        assert!(parse_notification(&raw).is_err());

        assert!(validate_mapping_key(&"a".repeat(MAX_ID_LEN + 1), "id").is_err());
        assert!(validate_mapping_key("app", &"a".repeat(MAX_ID_LEN + 1)).is_err());
        assert!(validate_mapping_key("app", "id").is_ok());
    }
}
