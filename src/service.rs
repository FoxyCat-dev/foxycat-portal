//! Shared async request coordination between the D-Bus backend and the iced
//! overlay runtime (`SPEC-PORTAL-001` FR-PORTAL-002/012/013).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::channel::oneshot;

use crate::config::PortalConfig;
use crate::portal_ui::PortalUiRuntime;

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

/// Shared state used by the D-Bus service, Request.Close handlers, the overlay
/// UI runtime and background capture workers.
pub struct ServiceShared {
    config: PortalConfig,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, PendingEntry>>,
    ui_runtime: Mutex<Option<Arc<PortalUiRuntime>>>,
}

impl ServiceShared {
    pub fn new(config: PortalConfig) -> Self {
        Self {
            config,
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            ui_runtime: Mutex::new(None),
        }
    }

    pub(crate) fn set_ui_runtime(&self, runtime: Arc<PortalUiRuntime>) {
        *self
            .ui_runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(runtime);
    }

    pub fn config(&self) -> &PortalConfig {
        &self.config
    }

    fn lock_pending(&self) -> MutexGuard<'_, HashMap<u64, PendingEntry>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ui_runtime(&self) -> Result<Arc<PortalUiRuntime>, String> {
        self.ui_runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "portal UI runtime is not configured".to_owned())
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

    pub(crate) fn fail_all_pending(&self, message: &str) {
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
        if let Ok(runtime) = self.ui_runtime() {
            runtime.send_overlay(command);
        }
    }

    /// Lazily starts the shared portal UI runtime and enqueues an overlay
    /// request.
    ///
    /// Returns a diagnostic when the Wayland display is unavailable or the UI
    /// thread cannot be started; callers map this to portal response code 2.
    pub fn open_ui_request(self: &Arc<Self>, id: u64) -> Result<(), String> {
        self.ui_runtime()?.open_overlay(id)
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
