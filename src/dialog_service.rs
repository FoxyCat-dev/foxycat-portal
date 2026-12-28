//! Async coordination between FileChooser/Access D-Bus methods and the iced
//! dialog UI thread (`SPEC-PORTAL-001` FR-PORTAL-003/004/009/012).
//!
//! Requests are completed through per-request oneshot channels; `Request.Close`
//! cancellation resolves the D-Bus method immediately and tells the UI thread
//! to destroy the matching window.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use foxycat_ui::iced::futures::channel::mpsc::{self, UnboundedSender};
use futures::channel::oneshot;
use tracing::{error, warn};
use zbus::zvariant::OwnedValue;

use crate::access::AccessDialogSpec;
use crate::config::PortalConfig;
use crate::file_chooser::{FileChooserMode, FileChooserOptions};
use crate::state::StateStore;

#[derive(Debug, Clone, PartialEq)]
pub struct DialogResult {
    pub response: u32,
    pub results: HashMap<String, OwnedValue>,
}

impl DialogResult {
    pub fn cancelled() -> Self {
        Self {
            response: 1,
            results: HashMap::new(),
        }
    }

    pub fn error() -> Self {
        Self {
            response: 2,
            results: HashMap::new(),
        }
    }

    pub fn success(results: HashMap<String, OwnedValue>) -> Self {
        Self {
            response: 0,
            results,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileChooserTask {
    pub id: u64,
    pub mode: FileChooserMode,
    pub title: String,
    pub options: FileChooserOptions,
    pub initial_dir: PathBuf,
    pub show_hidden: bool,
}

#[derive(Debug, Clone)]
pub struct AccessTask {
    pub id: u64,
    pub spec: AccessDialogSpec,
}

#[derive(Debug, Clone)]
pub enum DialogCommand {
    FileChooser(FileChooserTask),
    Access(AccessTask),
    Cancel(u64),
}

struct DialogUiState {
    tx: Option<UnboundedSender<DialogCommand>>,
}

pub struct DialogCoordinator {
    config: PortalConfig,
    state_store: Arc<StateStore>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<DialogResult>>>,
    ui: Mutex<DialogUiState>,
}

impl DialogCoordinator {
    pub fn new(config: PortalConfig, state_store: Arc<StateStore>) -> Arc<Self> {
        Arc::new(Self {
            config,
            state_store,
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            ui: Mutex::new(DialogUiState { tx: None }),
        })
    }

    pub fn config(&self) -> &PortalConfig {
        &self.config
    }

    pub fn state_store(&self) -> Arc<StateStore> {
        Arc::clone(&self.state_store)
    }

    fn lock_pending(&self) -> MutexGuard<'_, HashMap<u64, oneshot::Sender<DialogResult>>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_ui(&self) -> MutexGuard<'_, DialogUiState> {
        self.ui.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn create_request(&self) -> (u64, oneshot::Receiver<DialogResult>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.lock_pending().insert(id, tx);
        (id, rx)
    }

    pub fn discard_request(&self, id: u64) {
        self.lock_pending().remove(&id);
    }

    pub fn is_pending(&self, id: u64) -> bool {
        self.lock_pending().contains_key(&id)
    }

    pub fn complete_request(&self, id: u64, result: DialogResult) {
        if let Some(tx) = self.lock_pending().remove(&id) {
            let _ = tx.send(result);
        }
    }

    /// Cancels a pending dialog request: resolves the D-Bus caller with
    /// response 1 and asks the UI thread to close its window.
    pub fn cancel_request(&self, id: u64) {
        let removed = self.lock_pending().remove(&id);
        if let Some(tx) = removed {
            let _ = tx.send(DialogResult::cancelled());
            let ui = self.lock_ui();
            if let Some(sender) = &ui.tx
                && !sender.is_closed()
            {
                let _ = sender.unbounded_send(DialogCommand::Cancel(id));
            }
        }
    }

    fn fail_all_pending(&self, message: &str) {
        let entries: Vec<oneshot::Sender<DialogResult>> =
            self.lock_pending().drain().map(|(_, tx)| tx).collect();
        for tx in entries {
            let _ = tx.send(DialogResult::error());
        }
        warn!(diagnostic = message, "dialog runtime unavailable");
    }

    fn ensure_ui_runtime(self: &Arc<Self>) -> Result<UnboundedSender<DialogCommand>, String> {
        let wayland_display = std::env::var_os("WAYLAND_DISPLAY");
        let wayland_socket = std::env::var_os("WAYLAND_SOCKET");
        let has_wayland = wayland_display.is_some_and(|value| !value.is_empty())
            || wayland_socket.is_some_and(|value| !value.is_empty());
        if !has_wayland {
            return Err(
                "Wayland display is unavailable (WAYLAND_DISPLAY/WAYLAND_SOCKET not set)"
                    .to_owned(),
            );
        }

        let mut ui = self.lock_ui();
        if let Some(tx) = &ui.tx
            && !tx.is_closed()
        {
            return Ok(tx.clone());
        }

        let (tx, rx) = mpsc::unbounded();
        let coordinator = Arc::clone(self);
        let coordinator_for_exit = Arc::clone(self);
        let spawn_result = std::thread::Builder::new()
            .name("foxycat-portal-dialogs".to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::dialog_ui::run_dialogs(coordinator, rx)
                }));
                match result {
                    Ok(Ok(())) => warn!("portal dialog UI runtime stopped"),
                    Ok(Err(message)) => error!(%message, "portal dialog UI runtime failed"),
                    Err(_) => error!("portal dialog UI runtime panicked"),
                }
                coordinator_for_exit.fail_all_pending("Wayland dialog runtime is unavailable");
            });
        match spawn_result {
            Ok(_handle) => {
                ui.tx = Some(tx.clone());
                Ok(tx)
            }
            Err(error) => Err(format!("failed to spawn dialog UI thread: {error}")),
        }
    }

    pub fn open_file_chooser(self: &Arc<Self>, task: FileChooserTask) -> Result<(), String> {
        let sender = self.ensure_ui_runtime()?;
        sender
            .unbounded_send(DialogCommand::FileChooser(task))
            .map_err(|_| "dialog UI channel is closed".to_owned())
    }

    pub fn open_access(self: &Arc<Self>, task: AccessTask) -> Result<(), String> {
        let sender = self.ensure_ui_runtime()?;
        sender
            .unbounded_send(DialogCommand::Access(task))
            .map_err(|_| "dialog UI channel is closed".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-PORTAL-003, FR-PORTAL-012 — cancelling a pending dialog resolves
    /// its D-Bus waiter with response 1 exactly once.
    #[test]
    fn cancel_resolves_dialog_request_as_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StateStore::new(dir.path().join("state.toml")));
        let coordinator = DialogCoordinator::new(PortalConfig::default(), store);
        let (id, mut rx) = coordinator.create_request();
        assert!(coordinator.is_pending(id));
        coordinator.cancel_request(id);
        assert!(!coordinator.is_pending(id));
        let result = futures::executor::block_on(&mut rx).unwrap();
        assert_eq!(result.response, 1);
        assert!(result.results.is_empty());
        coordinator.complete_request(id, DialogResult::success(HashMap::new()));
        assert!(futures::executor::block_on(&mut rx).is_err());
    }

    /// REQ: FR-PORTAL-003, FR-PORTAL-012 — UI runtime failure fails all
    /// pending dialogs with response 2 instead of hanging.
    #[test]
    fn failing_all_pending_returns_error_results() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(StateStore::new(dir.path().join("state.toml")));
        let coordinator = DialogCoordinator::new(PortalConfig::default(), store);
        let (first, mut rx1) = coordinator.create_request();
        let (second, mut rx2) = coordinator.create_request();
        coordinator.fail_all_pending("no display");
        for rx in [&mut rx1, &mut rx2] {
            let result = futures::executor::block_on(rx).unwrap();
            assert_eq!(result.response, 2);
            assert!(result.results.is_empty());
        }
        assert!(!coordinator.is_pending(first));
        assert!(!coordinator.is_pending(second));
    }
}
