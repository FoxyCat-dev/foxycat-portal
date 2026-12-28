//! `portal.toml` schema, defaults and validation (`SPEC-PORTAL-001`
//! FR-PORTAL-011, FR-PORTAL-014).
//!
//! Configuration uses the shared `foxycat-config` loader (`SPEC-CFG-001`):
//! built-in defaults, then `/etc/foxycat/portal.toml`, then
//! `$XDG_CONFIG_HOME/foxycat/portal.toml`. Errors fall back to defaults with
//! diagnostics.

use std::path::PathBuf;

use foxycat_config::{
    Component, ConfigSchema, Constraint, LoadOptions, Loaded, load, load_and_log,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PortalConfig {
    pub file_chooser: FileChooserConfig,
    pub screenshot: ScreenshotConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FileChooserConfig {
    pub show_hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenshotConfig {
    /// Optional absolute screenshot destination directory. When unset, the
    /// default `$XDG_PICTURES_DIR/Screenshots` (or `$HOME/Pictures/Screenshots`)
    /// is resolved at capture time.
    pub save_directory: Option<PathBuf>,
}

impl ConfigSchema for PortalConfig {
    const COMPONENT: Component = Component::Portal;

    fn validate(&self) -> Vec<Constraint> {
        let mut issues = Vec::new();
        if let Some(directory) = &self.screenshot.save_directory
            && !directory.is_absolute()
        {
            issues.push(Constraint::error(
                "screenshot.save_directory",
                "must be an absolute path",
            ));
        }
        issues
    }
}

/// Loads `portal.toml` from the standard environment layers and logs
/// diagnostics using the `foxycat-config` logger.
pub fn load_portal_config() -> PortalConfig {
    let options = LoadOptions::for_schema::<PortalConfig>();
    load_and_log(&options).config
}

/// Loads configuration without logging, for tests and explicit callers.
pub fn load_portal_config_from(options: &LoadOptions) -> Loaded<PortalConfig> {
    load::<PortalConfig>(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use foxycat_config::Severity;
    use std::fs;

    fn options(dir: &std::path::Path) -> LoadOptions {
        LoadOptions::new(Component::Portal)
            .with_system_dir(dir.join("etc"))
            .with_xdg_config_home(dir.join("config"))
    }

    /// REQ: FR-PORTAL-011 — defaults provide `file_chooser.show_hidden=false`
    /// and no explicit screenshot directory (resolved from XDG at runtime).
    #[test]
    fn defaults_are_stable() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = load_portal_config_from(&options(dir.path()));
        assert!(!loaded.config.file_chooser.show_hidden);
        assert_eq!(loaded.config.screenshot.save_directory, None);
        assert!(!loaded.has_errors());
        assert!(loaded.diagnostics.is_empty());
    }

    /// REQ: FR-PORTAL-011, FR-PORTAL-014 — user layer loads show_hidden and an
    /// absolute save_directory.
    #[test]
    fn loads_absolute_screenshot_directory_and_hidden_toggle() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config/foxycat");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("portal.toml"),
            "[file_chooser]\nshow_hidden = true\n[screenshot]\nsave_directory = \"/tmp/foxycat-shots\"\n",
        )
        .unwrap();

        let loaded = load_portal_config_from(&options(dir.path()));
        assert!(!loaded.has_errors());
        assert!(loaded.config.file_chooser.show_hidden);
        assert_eq!(
            loaded.config.screenshot.save_directory,
            Some(PathBuf::from("/tmp/foxycat-shots"))
        );
    }

    /// REQ: FR-PORTAL-011, FR-PORTAL-014 — relative save_directory is a
    /// validation error and falls back to built-in defaults with diagnostics.
    #[test]
    fn rejects_relative_screenshot_directory_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config/foxycat");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("portal.toml"),
            "[file_chooser]\nshow_hidden = true\n[screenshot]\nsave_directory = \"relative/shots\"\n",
        )
        .unwrap();

        let loaded = load_portal_config_from(&options(dir.path()));
        assert!(loaded.used_defaults);
        assert!(!loaded.config.file_chooser.show_hidden);
        assert_eq!(loaded.config.screenshot.save_directory, None);
        assert!(loaded.errors().any(|diagnostic| {
            diagnostic.severity == Severity::Error
                && diagnostic
                    .key_path
                    .as_deref()
                    .is_some_and(|key| key.contains("save_directory"))
        }));
    }

    /// REQ: FR-PORTAL-011 — unknown keys warn and keep valid values.
    #[test]
    fn unknown_keys_warn_without_dropping_config() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config/foxycat");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("portal.toml"),
            "[screenshot]\nsave_directory = \"/tmp/x\"\nunknown_key = 1\n",
        )
        .unwrap();

        let loaded = load_portal_config_from(&options(dir.path()));
        assert!(!loaded.has_errors());
        assert_eq!(
            loaded.config.screenshot.save_directory,
            Some(PathBuf::from("/tmp/x"))
        );
        assert!(loaded.warnings().next().is_some());
    }
}
