//! Shared async request coordination between the D-Bus backend and the iced
//! overlay runtime (`SPEC-PORTAL-001` FR-PORTAL-002/012/013).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::channel::{mpsc, oneshot};
use tracing::{error, warn};

use crate::config::PortalConfig;

/// Portal request completion outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Success(PathBuf),
    Cancelled,
    Error(String),
}

/// Commands sent from the D-Bus side to the iced overlay runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCommand {
    Open(u64),
    Cancel(u64),
}

/// Result of one background capture worker.
pub type CaptureResult = (u64, Outcome);

struct PendingEntry {
    tx: Option<oneshot::Sender<Outcome>>,
}

#[derive(Default)]
struct UiManager {
    tx: Option<mpsc::UnboundedSender<UiCommand>>,
}

/// Shared state used by the D-Bus service, Request.Close handlers, the overlay
/// UI runtime and background capture workers.
pub struct ServiceShared {
    config: PortalConfig,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, PendingEntry>>,
    ui: Mutex<UiManager>,
}

impl ServiceShared {
    pub fn new(config: PortalConfig) -> Self {
        Self {
            config,
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            ui: Mutex::new(UiManager::default()),
        }
    }

    pub fn config(&self) -> &PortalConfig {
        &self.config
    }

    fn lock_pending(&self) -> MutexGuard<'_, HashMap<u64, PendingEntry>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_ui(&self) -> MutexGuard<'_, UiManager> {
        self.ui.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers a new pending screenshot request and returns its id and
    /// completion receiver.
    pub fn create_request(&self) -> (u64, oneshot::Receiver<Outcome>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.lock_pending()
            .insert(id, PendingEntry { tx: Some(tx) });
        (id, rx)
    }

    /// Removes a pending request without replying (used when setup fails and
    /// the method returns an error synchronously).
    pub fn discard_request(&self, id: u64) {
        if let Some(mut entry) = self.lock_pending().remove(&id)
            && let Some(tx) = entry.tx.take()
        {
            drop(tx);
        }
    }

    /// Completes a pending request, ignored if it was already cancelled.
    pub fn complete_request(&self, id: u64, outcome: Outcome) {
        if let Some(mut entry) = self.lock_pending().remove(&id)
            && let Some(tx) = entry.tx.take()
        {
            let _ = tx.send(outcome);
        }
    }

    /// True while `id` is still pending (used by UI before opening an
    /// overlay to skip requests canceled early).
    pub fn is_pending(&self, id: u64) -> bool {
        self.lock_pending().contains_key(&id)
    }

    /// Cancels a pending request from `org.freedesktop.impl.portal.Request.Close`
    /// or an internal abort: replies cancelled and hides any UI overlays.
    pub fn cancel_request(&self, id: u64) {
        let entry = self.lock_pending().remove(&id);
        if let Some(mut entry) = entry
            && let Some(tx) = entry.tx.take()
        {
            let _ = tx.send(Outcome::Cancelled);
        }
        self.send_ui(UiCommand::Cancel(id));
    }

    fn fail_all_pending(&self, message: &str) {
        let entries: Vec<PendingEntry> = self
            .lock_pending()
            .drain()
            .map(|(_, value)| value)
            .collect();
        for mut entry in entries {
            if let Some(tx) = entry.tx.take() {
                let _ = tx.send(Outcome::Error(message.to_owned()));
            }
        }
    }

    fn send_ui(&self, command: UiCommand) {
        let ui = self.lock_ui();
        if let Some(tx) = &ui.tx
            && !tx.is_closed()
        {
            let _ = tx.unbounded_send(command);
        }
    }

    /// Lazily starts the iced overlay runtime thread and enqueues a request.
    ///
    /// Returns a diagnostic when the Wayland display is unavailable or the UI
    /// thread cannot be started; callers map this to portal response code 2.
    pub fn open_ui_request(self: &Arc<Self>, id: u64) -> Result<(), String> {
        let sender = self.ensure_ui_runtime()?;
        sender
            .unbounded_send(UiCommand::Open(id))
            .map_err(|_| "overlay UI channel is closed".to_owned())
    }

    fn ensure_ui_runtime(self: &Arc<Self>) -> Result<mpsc::UnboundedSender<UiCommand>, String> {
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
        let shared_for_thread = Arc::clone(self);
        let shared_for_exit = Arc::clone(self);
        let spawn_result = std::thread::Builder::new()
            .name("foxycat-portal-ui".to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::ui::run_ui(Arc::clone(&shared_for_thread), rx)
                }));
                match result {
                    Ok(Ok(())) => warn!("portal overlay UI runtime stopped"),
                    Ok(Err(message)) => error!(%message, "portal overlay UI runtime failed"),
                    Err(_) => error!("portal overlay UI runtime panicked"),
                }
                shared_for_exit.fail_all_pending("Wayland overlay runtime is unavailable");
            });
        match spawn_result {
            Ok(_handle) => {
                ui.tx = Some(tx.clone());
                Ok(tx)
            }
            Err(error) => Err(format!("failed to spawn overlay UI thread: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-PORTAL-002, FR-PORTAL-012 — cancelling a pending request
    /// resolves it as cancelled, and a second completion is a no-op.
    #[test]
    fn cancel_resolves_once_and_ignores_late_outcome() {
        let shared = Arc::new(ServiceShared::new(PortalConfig::default()));
        let (id, mut rx) = shared.create_request();
        assert!(shared.is_pending(id));
        shared.cancel_request(id);
        assert!(!shared.is_pending(id));
        assert_eq!(futures::executor::block_on(&mut rx), Ok(Outcome::Cancelled));
        shared.complete_request(id, Outcome::Success(PathBuf::from("/tmp/x.png")));
        assert_eq!(futures::executor::block_on(&mut rx), Err(oneshot::Canceled));
    }

    /// REQ: FR-PORTAL-002, FR-PORTAL-012 — UI thread exit fails all remaining
    /// requests with an error instead of hanging.
    #[test]
    fn failing_all_pending_reports_errors() {
        let shared = ServiceShared::new(PortalConfig::default());
        let (first, mut rx1) = shared.create_request();
        let (second, mut rx2) = shared.create_request();
        shared.fail_all_pending("no display");
        for rx in [&mut rx1, &mut rx2] {
            assert!(matches!(
                futures::executor::block_on(rx),
                Ok(Outcome::Error(message)) if message == "no display"
            ));
        }
        assert!(!shared.is_pending(first));
        assert!(!shared.is_pending(second));
    }
}
