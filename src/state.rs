//! Persistent portal state (`SPEC-PORTAL-001` FR-PORTAL-011).
//!
//! State is stored in `$XDG_STATE_HOME/foxycat-portal/state.toml` (falling
//! back to `$HOME/.local/state/foxycat-portal/state.toml`) and written
//! atomically after successful file-chooser operations. Missing or corrupt
//! state falls back to defaults with a diagnostic.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

static STATE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PortalState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_file_chooser_dir: Option<PathBuf>,
}

/// Resolves the state file path from XDG state/home environment variables.
pub fn resolve_state_path(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(state_home) = env("XDG_STATE_HOME") {
        let path = PathBuf::from(state_home);
        if path.is_absolute() && !path.as_os_str().is_empty() {
            return path.join("foxycat-portal").join("state.toml");
        }
    }
    if let Some(home) = env("HOME") {
        let home = PathBuf::from(home);
        if home.is_absolute() && !home.as_os_str().is_empty() {
            return home
                .join(".local")
                .join("state")
                .join("foxycat-portal")
                .join("state.toml");
        }
    }
    PathBuf::from(".local/state/foxycat-portal/state.toml")
}

/// Resolves the state file path from the current process environment.
pub fn current_state_path() -> PathBuf {
    resolve_state_path(|key| std::env::var_os(key))
}

/// Atomic state file store.
#[derive(Debug, Clone)]
pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn from_env() -> Self {
        Self::new(current_state_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads state, tolerating a missing or corrupt file by falling back to
    /// defaults (corruption is logged without leaking unrelated data).
    pub fn load(&self) -> PortalState {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return PortalState::default(),
            Err(_) => {
                tracing::warn!("could not read portal state; using defaults");
                return PortalState::default();
            }
        };
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                tracing::warn!("portal state is not valid UTF-8; using defaults");
                return PortalState::default();
            }
        };
        let mut state: PortalState = match toml::from_str(&text) {
            Ok(state) => state,
            Err(_) => {
                tracing::warn!("portal state is corrupt; using defaults");
                return PortalState::default();
            }
        };
        if let Some(directory) = &state.last_file_chooser_dir
            && (!directory.is_absolute() || !directory.is_dir())
        {
            tracing::warn!("remembered file-chooser directory is unusable; ignoring");
            state.last_file_chooser_dir = None;
        }
        state
    }

    /// Atomically records `directory` as the last confirmed file-chooser
    /// directory, preserving unrelated state fields if present.
    pub fn save_last_file_chooser_dir(&self, directory: &Path) -> Result<(), String> {
        if !directory.is_absolute() {
            return Err("last_file_chooser_dir must be an absolute path".to_owned());
        }
        let mut state = self.load();
        state.last_file_chooser_dir = Some(directory.to_path_buf());
        let serialized =
            toml::to_string(&state).map_err(|error| format!("failed to encode state: {error}"))?;
        self.write_atomic(serialized.as_bytes())
    }

    fn write_atomic(&self, bytes: &[u8]) -> Result<(), String> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| "state file path has no parent directory".to_owned())?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create state directory: {error}"))?;
        let (temp_path, mut file) = self
            .create_temp_file(parent)
            .map_err(|error| format!("failed to create temporary state file: {error}"))?;
        let result = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(error) = result {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("failed to write state file: {error}"));
        }
        if let Err(error) = fs::rename(&temp_path, &self.path) {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("failed to publish state file: {error}"));
        }
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    }

    fn create_temp_file(&self, parent: &Path) -> io::Result<(PathBuf, File)> {
        for _ in 0..64 {
            let counter = STATE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = format!(".state-{}-{counter}.tmp", std::process::id());
            let path = parent.join(name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => return Ok((path, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a temporary state file",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-PORTAL-011 — state path follows XDG_STATE_HOME then HOME.
    #[test]
    fn resolves_state_path_with_xdg_precedence() {
        let env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(OsString::from("/state/base")),
            "HOME" => Some(OsString::from("/home/alice")),
            _ => None,
        };
        assert_eq!(
            resolve_state_path(env),
            PathBuf::from("/state/base/foxycat-portal/state.toml")
        );

        let home_only = |key: &str| match key {
            "HOME" => Some(OsString::from("/home/alice")),
            _ => None,
        };
        assert_eq!(
            resolve_state_path(home_only),
            PathBuf::from("/home/alice/.local/state/foxycat-portal/state.toml")
        );

        let relative_xdg = |key: &str| match key {
            "XDG_STATE_HOME" => Some(OsString::from("relative")),
            "HOME" => Some(OsString::from("/home/alice")),
            _ => None,
        };
        assert_eq!(
            resolve_state_path(relative_xdg),
            PathBuf::from("/home/alice/.local/state/foxycat-portal/state.toml")
        );
    }

    /// REQ: FR-PORTAL-011 — missing and corrupt state fall back to defaults.
    #[test]
    fn missing_and_corrupt_state_fall_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("state/foxycat-portal/state.toml"));
        assert_eq!(store.load(), PortalState::default());

        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), "not = [valid toml").unwrap();
        assert_eq!(store.load(), PortalState::default());

        fs::write(store.path(), "last_file_chooser_dir = \"/does/not/exist\"").unwrap();
        assert_eq!(store.load(), PortalState::default());
    }

    /// REQ: FR-PORTAL-011 — successful saves atomically persist the last
    /// directory and update existing state without leftover temp files.
    #[test]
    fn saves_last_directory_atomically_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("Documents");
        fs::create_dir_all(&docs).unwrap();
        let state_path = dir.path().join("state/foxycat-portal/state.toml");
        let store = StateStore::new(state_path);
        store.save_last_file_chooser_dir(&docs).unwrap();
        assert_eq!(
            store.load().last_file_chooser_dir.as_deref(),
            Some(docs.as_path())
        );

        let downloads = dir.path().join("Downloads");
        fs::create_dir_all(&downloads).unwrap();
        store.save_last_file_chooser_dir(&downloads).unwrap();
        assert_eq!(
            store.load().last_file_chooser_dir.as_deref(),
            Some(downloads.as_path())
        );
        let entries: Vec<_> = fs::read_dir(store.path().parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("state.toml")]);
        assert!(
            store
                .save_last_file_chooser_dir(Path::new("relative"))
                .is_err()
        );
    }
}
