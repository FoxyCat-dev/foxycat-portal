//! Read-only Settings portal backend (`SPEC-PORTAL-001` FR-PORTAL-008).
//!
//! Exposes FoxyCat's appearance preferences through
//! `org.freedesktop.impl.portal.Settings`. Values are derived from the
//! default `foxycat-theme` tokens at call time; unknown namespaces or keys
//! produce standard D-Bus errors.

use std::collections::HashMap;

use foxycat_theme::Theme;
use zbus::{
    interface,
    zvariant::{OwnedValue, StructureBuilder, Value},
};

pub const SETTINGS_INTERFACE: &str = "org.freedesktop.impl.portal.Settings";
pub const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
pub const SETTINGS_VERSION: u32 = 1;

fn owned(value: Value<'static>) -> OwnedValue {
    OwnedValue::try_from(value).expect("static setting variant is serializable")
}

fn accent_value(theme: &Theme) -> OwnedValue {
    let (r, g, b, _) = theme.colors.primary.channels_f64();
    let structure = StructureBuilder::new()
        .append_field(Value::F64(r))
        .append_field(Value::F64(g))
        .append_field(Value::F64(b))
        .build()
        .expect("accent color has three components");
    owned(Value::Structure(structure))
}

/// Builds the `org.freedesktop.appearance` key/value map from `theme`.
pub fn appearance_values_for_theme(theme: &Theme) -> HashMap<String, OwnedValue> {
    let mut values = HashMap::new();
    values.insert("color-scheme".to_owned(), owned(Value::U32(1)));
    values.insert("accent-color".to_owned(), accent_value(theme));
    values.insert("contrast".to_owned(), owned(Value::U32(0)));
    values
}

/// Builds the current `org.freedesktop.appearance` values from the default
/// theme at call time.
pub fn appearance_values() -> HashMap<String, OwnedValue> {
    appearance_values_for_theme(&Theme::default_theme())
}

/// Implements the Settings `Read` lookup for the supported namespaces.
pub fn read_setting(namespace: &str, key: &str) -> Option<OwnedValue> {
    if namespace != APPEARANCE_NAMESPACE {
        return None;
    }
    appearance_values().remove(key)
}

/// Matches a namespace against the simple trailing-glob filters used by
/// `ReadAll` (`[]` / `""` match all, `"org.example.*"` matches the prefix).
pub fn namespace_matches(namespace: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    patterns.iter().any(|pattern| {
        if pattern.is_empty() {
            true
        } else if let Some(prefix) = pattern.strip_suffix('*') {
            namespace.starts_with(prefix)
        } else {
            namespace == pattern
        }
    })
}

/// Implements the Settings `ReadAll` lookup with namespace filtering.
pub fn read_all_settings(namespaces: &[String]) -> HashMap<String, HashMap<String, OwnedValue>> {
    let mut result = HashMap::new();
    if namespace_matches(APPEARANCE_NAMESPACE, namespaces) {
        result.insert(APPEARANCE_NAMESPACE.to_owned(), appearance_values());
    }
    result
}

/// D-Bus `org.freedesktop.impl.portal.Settings` interface.
#[derive(Debug, Default)]
pub struct SettingsPortal;

#[interface(name = "org.freedesktop.impl.portal.Settings")]
impl SettingsPortal {
    /// Returns a single setting value; unknown namespace/key yields a
    /// standard D-Bus error.
    #[zbus(out_args("value"))]
    fn read(&self, namespace: String, key: String) -> zbus::fdo::Result<OwnedValue> {
        read_setting(&namespace, &key).ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs(format!(
                "unknown setting namespace {namespace:?} key {key:?}"
            ))
        })
    }

    /// Returns all matching namespaces and keys.
    #[zbus(out_args("value"))]
    fn read_all(&self, namespaces: Vec<String>) -> HashMap<String, HashMap<String, OwnedValue>> {
        read_all_settings(&namespaces)
    }

    /// Emitted when a setting changes (values are currently read-only and
    /// static for the lifetime of the session).
    #[zbus(signal)]
    async fn setting_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: OwnedValue,
    ) -> zbus::Result<()>;

    #[zbus(property(emits_changed_signal = "false"), name = "version")]
    fn version(&self) -> u32 {
        SETTINGS_VERSION
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foxycat_theme::Color;

    /// REQ: FR-PORTAL-008 — appearance values reflect theme tokens and
    /// expected portal types/values.
    #[test]
    fn appearance_values_match_theme_and_portal_spec() {
        let values = appearance_values();
        assert_eq!(
            u32::try_from(values.get("color-scheme").unwrap()).unwrap(),
            1
        );
        assert_eq!(u32::try_from(values.get("contrast").unwrap()).unwrap(), 0);

        let accent = values.get("accent-color").unwrap();
        let structure = <zbus::zvariant::Structure<'_>>::try_from(&**accent).unwrap();
        let fields = structure.fields();
        assert_eq!(fields.len(), 3);
        let (r, g, b, _) = Theme::default_theme().colors.primary.channels_f64();
        assert_eq!(f64::try_from(&fields[0]).unwrap(), r);
        assert_eq!(f64::try_from(&fields[1]).unwrap(), g);
        assert_eq!(f64::try_from(&fields[2]).unwrap(), b);

        let mut custom = Theme::default_theme();
        custom.colors.primary = Color::opaque(0x12, 0x34, 0x56);
        let custom_values = appearance_values_for_theme(&custom);
        let accent = custom_values.get("accent-color").unwrap();
        let fields = <zbus::zvariant::Structure<'_>>::try_from(&**accent)
            .unwrap()
            .into_fields();
        assert_eq!(f64::try_from(&fields[0]).unwrap(), f64::from(0x12) / 255.0);
        assert_eq!(f64::try_from(&fields[1]).unwrap(), f64::from(0x34) / 255.0);
        assert_eq!(f64::try_from(&fields[2]).unwrap(), f64::from(0x56) / 255.0);
    }

    /// REQ: FR-PORTAL-008 — Read returns supported keys and rejects unknown
    /// namespaces/keys; ReadAll applies namespace filters.
    #[test]
    fn read_and_read_all_filter_supported_settings() {
        assert!(read_setting(APPEARANCE_NAMESPACE, "color-scheme").is_some());
        assert!(read_setting(APPEARANCE_NAMESPACE, "accent-color").is_some());
        assert!(read_setting(APPEARANCE_NAMESPACE, "contrast").is_some());
        assert!(read_setting(APPEARANCE_NAMESPACE, "missing").is_none());
        assert!(read_setting("org.example.other", "color-scheme").is_none());

        let all = read_all_settings(&[]);
        assert!(all.contains_key(APPEARANCE_NAMESPACE));
        assert!(read_all_settings(&["".to_owned()]).contains_key(APPEARANCE_NAMESPACE));
        assert!(
            read_all_settings(&["org.freedesktop.*".to_owned()]).contains_key(APPEARANCE_NAMESPACE)
        );
        assert!(
            read_all_settings(&["org.freedesktop.appearance".to_owned()])
                .contains_key(APPEARANCE_NAMESPACE)
        );
        assert!(
            !read_all_settings(&["org.example.*".to_owned()]).contains_key(APPEARANCE_NAMESPACE)
        );
        assert!(
            !read_all_settings(&["org.freedesktop.app".to_owned()])
                .contains_key(APPEARANCE_NAMESPACE)
        );
    }
}
