//! Shared iced_exwlshell runtime for the portal's overlay and dialog UIs
//! (`SPEC-PORTAL-001` FR-PORTAL-003).
//!
//! `iced_exwlshell` stores its Wayland connection in a process-wide OnceLock,
//! so the Screenshot overlay and the FileChooser/Access dialogs must share one
//! runtime instead of spawning one iced loop per surface kind. The combined
//! application dispatches layer-shell overlay windows and normal xdg-shell
//! dialog windows to their respective state machines.

use std::sync::{Arc, Mutex, Weak};

use foxycat_ui::iced::futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use foxycat_ui::iced::{Element, Subscription, Task, Theme};
use foxycat_ui::shell::{
    ExWlSettings, ExWlShellCustomActionWithId, LayerShellSettings, StartMode, channel, daemon,
};
use tracing::{error, warn};

use crate::dialog_service::{DialogCommand, DialogCoordinator};
use crate::dialog_ui;
use crate::service::{ServiceShared, UiCommand};
use crate::ui;

#[derive(Debug, Clone)]
pub(crate) enum PortalUiMessage {
    Overlay(ui::Message),
    Dialog(dialog_ui::Message),
}

impl TryInto<ExWlShellCustomActionWithId> for PortalUiMessage {
    type Error = PortalUiMessage;

    fn try_into(self) -> Result<ExWlShellCustomActionWithId, Self::Error> {
        match self {
            Self::Overlay(message) => message.try_into().map_err(PortalUiMessage::Overlay),
            Self::Dialog(message) => message.try_into().map_err(PortalUiMessage::Dialog),
        }
    }
}

struct PortalUiApp {
    overlay: ui::OverlayApp,
    dialogs: dialog_ui::DialogApp,
}

impl PortalUiApp {
    fn subscription(&self) -> Subscription<PortalUiMessage> {
        Subscription::batch([
            self.overlay.subscription().map(PortalUiMessage::Overlay),
            self.dialogs.subscription().map(PortalUiMessage::Dialog),
        ])
    }

    fn update(&mut self, message: PortalUiMessage) -> Task<PortalUiMessage> {
        match message {
            PortalUiMessage::Overlay(message) => {
                self.overlay.update(message).map(PortalUiMessage::Overlay)
            }
            PortalUiMessage::Dialog(message) => {
                self.dialogs.update(message).map(PortalUiMessage::Dialog)
            }
        }
    }

    fn view(&self, window: foxycat_ui::iced::window::Id) -> Element<'_, PortalUiMessage> {
        if self.dialogs.owns_window(window) {
            self.dialogs.view(window).map(PortalUiMessage::Dialog)
        } else {
            self.overlay.view(window).map(PortalUiMessage::Overlay)
        }
    }
}

#[derive(Clone)]
struct UiChannels {
    overlay_tx: UnboundedSender<UiCommand>,
    dialog_tx: UnboundedSender<DialogCommand>,
}

/// Lazily starts the single combined portal UI runtime and routes commands to
/// the overlay and dialog state machines.
pub struct PortalUiRuntime {
    shared: Weak<ServiceShared>,
    dialogs: Weak<DialogCoordinator>,
    channels: Mutex<Option<UiChannels>>,
}

impl PortalUiRuntime {
    pub fn new(shared: Weak<ServiceShared>, dialogs: Weak<DialogCoordinator>) -> Self {
        Self {
            shared,
            dialogs,
            channels: Mutex::new(None),
        }
    }

    pub fn open_overlay(&self, id: u64) -> Result<(), String> {
        let channels = self.ensure()?;
        channels
            .overlay_tx
            .unbounded_send(UiCommand::Open(id))
            .map_err(|_| "overlay UI channel is closed".to_owned())
    }

    pub fn open_dialog(&self, command: DialogCommand) -> Result<(), String> {
        let channels = self.ensure()?;
        channels
            .dialog_tx
            .unbounded_send(command)
            .map_err(|_| "dialog UI channel is closed".to_owned())
    }

    pub fn send_overlay(&self, command: UiCommand) {
        if let Some(channels) = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            let _ = channels.overlay_tx.unbounded_send(command);
        }
    }

    pub fn send_dialog(&self, command: DialogCommand) {
        if let Some(channels) = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            let _ = channels.dialog_tx.unbounded_send(command);
        }
    }

    fn ensure(&self) -> Result<UiChannels, String> {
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

        let mut guard = self
            .channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(channels) = guard.as_ref()
            && !channels.overlay_tx.is_closed()
            && !channels.dialog_tx.is_closed()
        {
            return Ok(channels.clone());
        }

        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| "portal service is no longer available".to_owned())?;
        let dialogs = self
            .dialogs
            .upgrade()
            .ok_or_else(|| "dialog coordinator is no longer available".to_owned())?;

        let (overlay_tx, overlay_rx) = mpsc::unbounded();
        let (dialog_tx, dialog_rx) = mpsc::unbounded();
        let shared_for_thread = Arc::clone(&shared);
        let dialogs_for_thread = Arc::clone(&dialogs);
        let shared_for_exit = Arc::clone(&shared);
        let dialogs_for_exit = Arc::clone(&dialogs);
        let spawn_result = std::thread::Builder::new()
            .name("foxycat-portal-ui".to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_portal_ui(shared_for_thread, dialogs_for_thread, overlay_rx, dialog_rx)
                }));
                match result {
                    Ok(Ok(())) => warn!("portal UI runtime stopped"),
                    Ok(Err(message)) => error!(%message, "portal UI runtime failed"),
                    Err(_) => error!("portal UI runtime panicked"),
                }
                shared_for_exit.fail_all_pending("Wayland overlay runtime is unavailable");
                dialogs_for_exit.fail_all_pending("Wayland dialog runtime is unavailable");
            });
        match spawn_result {
            Ok(_handle) => {
                let channels = UiChannels {
                    overlay_tx,
                    dialog_tx,
                };
                *guard = Some(channels.clone());
                Ok(channels)
            }
            Err(error) => Err(format!("failed to spawn portal UI thread: {error}")),
        }
    }
}

fn run_portal_ui(
    shared: Arc<ServiceShared>,
    dialogs: Arc<DialogCoordinator>,
    overlay_rx: UnboundedReceiver<UiCommand>,
    dialog_rx: UnboundedReceiver<DialogCommand>,
) -> Result<(), String> {
    let (shell_broadcast, shell_events) = channel();
    let (overlay, _) = ui::boot_overlay(shared, overlay_rx, shell_events);
    let (dialog_app, _) = dialog_ui::boot_dialog(dialogs, dialog_rx);
    let app = PortalUiApp {
        overlay,
        dialogs: dialog_app,
    };
    let init = Mutex::new(Some(app));
    let boot = move || {
        let state = init
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("portal UI boot must only run once");
        (state, Task::none())
    };

    daemon(
        boot,
        "foxycat-portal",
        PortalUiApp::update,
        PortalUiApp::view,
    )
    .title(|state: &PortalUiApp, window| state.dialogs.window_title(window))
    .theme(
        |state: &PortalUiApp, window: foxycat_ui::iced::window::Id| {
            if state.dialogs.owns_window(window) {
                state.dialogs.iced_theme()
            } else {
                state.overlay.iced_theme()
            }
        },
    )
    .style(|state: &PortalUiApp, _: &Theme| state.dialogs.iced_style())
    .subscription(PortalUiApp::subscription)
    .wl_settings(ExWlSettings {
        layer_settings: LayerShellSettings {
            start_mode: StartMode::Background,
            ..Default::default()
        },
        shell_broadcast,
        keep_compositor_alive: true,
        ..Default::default()
    })
    .run()
    .map_err(|error| error.to_string())
}
