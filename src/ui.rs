//! iced + `foxycat-ui` layer-shell screenshot overlay (`SPEC-PORTAL-001`
//! FR-PORTAL-003/010/013).
//!
//! The daemon runs on its own thread with a background layer-shell runtime.
//! For each request it first captures a frozen logical-orientation frame of
//! every connected output, then creates an overlay surface per output showing
//! that preview under a translucent theme scrim with an un-dimmed selection
//! cutout. This keeps the desktop visible through the tiny-skia software
//! renderer even though its Wayland layer surfaces present opaque pixels.
//! Overlay surfaces are closed and awaited before the final fresh
//! separate-connection screencopy capture starts.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use foxycat_ui::iced::futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use foxycat_ui::iced::futures::{StreamExt, stream::BoxStream};
use foxycat_ui::iced::keyboard::{Event as KeyboardEvent, Key, key::Named};
use foxycat_ui::iced::widget::{
    Space, button, column, container, image as image_widget, mouse_area, row, stack, text,
};
use foxycat_ui::iced::{
    self, Alignment, Border, Color, ContentFit, Element, Length, Point, Subscription, Task, Theme,
    mouse,
};
use foxycat_ui::shell::{
    ExWlSettings, ExWlShellCustomAction, ExWlShellCustomActionWithId, KeyboardInteractivity,
    LayerShellSettings, NewLayerShellSettings, ShellEvent, ShellReceiver, StartMode, channel,
    daemon,
};
use foxycat_ui::theme::Theme as FoxyTheme;
use foxycat_ui::{icons, style, surfaces};
use tracing::debug;

use crate::capture::{
    CaptureRequest, OutputTarget, capture_screenshot, output_logical_position, output_logical_size,
    transform_from_wl,
};
use crate::geometry::Rect;
use crate::locale::{ScreenshotStrings, current_locale};
use crate::service::{CaptureResult, Outcome, ServiceShared, UiCommand};

#[derive(Clone)]
struct UiStateSlot(Arc<Mutex<Option<UnboundedReceiver<UiCommand>>>>);

impl Hash for UiStateSlot {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

#[derive(Clone)]
struct CaptureStateSlot(Arc<Mutex<Option<UnboundedReceiver<CaptureResult>>>>);

impl Hash for CaptureStateSlot {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

type PreviewResult = (u64, Vec<(u32, Result<image_widget::Handle, String>)>);

#[derive(Clone)]
struct PreviewStateSlot(Arc<Mutex<Option<UnboundedReceiver<PreviewResult>>>>);

impl Hash for PreviewStateSlot {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OutputSnapshot {
    id: u32,
    name: Option<String>,
    description: Option<String>,
    logical_position: (i32, i32),
    logical_size: (i32, i32),
    scale_factor: i32,
    transform: crate::geometry::Transform,
    model: String,
    make: String,
}

impl OutputSnapshot {
    fn from_info(info: &foxycat_ui::outputs::ExWlOutputInfo) -> Option<Self> {
        let logical_size = output_logical_size(&info.info)?;
        Some(Self {
            id: info.id,
            name: info.name.clone(),
            description: info.description.clone(),
            logical_position: output_logical_position(&info.info),
            logical_size,
            scale_factor: info.scale_factor.max(1),
            transform: transform_from_wl(info.transform),
            model: info.model.clone(),
            make: info.make.clone(),
        })
    }

    fn target(&self) -> OutputTarget {
        OutputTarget {
            name: self.name.clone(),
            description: self.description.clone(),
            logical_position: self.logical_position,
            logical_size: self.logical_size,
            scale_factor: self.scale_factor,
            transform: self.transform,
            model: self.model.clone(),
            make: self.make.clone(),
        }
    }
}

#[derive(Debug, Clone)]
enum Message {
    NewLayerShell {
        settings: NewLayerShellSettings,
        id: iced::window::Id,
    },
    UiCommand(UiCommand),
    Shell(ShellEvent),
    WindowClosed(iced::window::Id),
    CloseRequested(iced::window::Id),
    SelectArea(iced::window::Id),
    FullScreen(iced::window::Id),
    CancelRequest(iced::window::Id),
    Escape(iced::window::Id),
    PointerPressed(iced::window::Id),
    PointerMoved {
        window: iced::window::Id,
        position: Point,
    },
    PointerReleased(iced::window::Id),
    PreviewFinished(PreviewResult),
    CaptureFinished(CaptureResult),
}

impl TryInto<ExWlShellCustomActionWithId> for Message {
    type Error = Message;

    fn try_into(self) -> Result<ExWlShellCustomActionWithId, Self::Error> {
        match self {
            Self::NewLayerShell { settings, id } => Ok(ExWlShellCustomActionWithId::new(
                None,
                ExWlShellCustomAction::NewLayerShell { settings, id },
            )),
            other => Err(other),
        }
    }
}

fn open_layer(settings: NewLayerShellSettings) -> (iced::window::Id, Task<Message>) {
    let id = iced::window::Id::unique();
    (id, Task::done(Message::NewLayerShell { settings, id }))
}

fn ui_command_stream(slot: &UiStateSlot) -> BoxStream<'static, Message> {
    let receiver = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    futures::stream::unfold(receiver, |receiver| async move {
        let mut receiver = receiver?;
        let command = receiver.next().await?;
        Some((Message::UiCommand(command), Some(receiver)))
    })
    .boxed()
}

fn capture_result_stream(slot: &CaptureStateSlot) -> BoxStream<'static, Message> {
    let receiver = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    futures::stream::unfold(receiver, |receiver| async move {
        let mut receiver = receiver?;
        let result = receiver.next().await?;
        Some((Message::CaptureFinished(result), Some(receiver)))
    })
    .boxed()
}

fn preview_result_stream(slot: &PreviewStateSlot) -> BoxStream<'static, Message> {
    let receiver = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    futures::stream::unfold(receiver, |receiver| async move {
        let mut receiver = receiver?;
        let result = receiver.next().await?;
        Some((Message::PreviewFinished(result), Some(receiver)))
    })
    .boxed()
}

fn raw_event_filter(
    event: iced::Event,
    _status: iced::event::Status,
    window: iced::window::Id,
) -> Option<Message> {
    match event {
        iced::Event::Keyboard(KeyboardEvent::KeyPressed {
            key: Key::Named(Named::Escape),
            ..
        }) => Some(Message::Escape(window)),
        iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
            Some(Message::PointerReleased(window))
        }
        iced::Event::Mouse(mouse::Event::CursorMoved { position }) => {
            Some(Message::PointerMoved { window, position })
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
enum Interaction {
    Chooser,
    Area {
        drag_window: Option<iced::window::Id>,
        start: Option<(f32, f32)>,
        current: Option<(f32, f32)>,
    },
}

#[derive(Debug, Clone)]
enum PendingOutcome {
    Cancel,
    Capture(CaptureRequest),
}

#[derive(Debug, Clone)]
enum Stage {
    WaitingForOutputs,
    PreparingPreview,
    Interactive(Interaction),
    Closing(PendingOutcome),
    Capturing,
}

struct ActiveRequest {
    id: u64,
    windows: BTreeSet<iced::window::Id>,
    stage: Stage,
    previews: HashMap<u32, image_widget::Handle>,
    cancelled: bool,
}

struct OverlayApp {
    shared: Arc<ServiceShared>,
    shell_events: ShellReceiver,
    tokens: FoxyTheme,
    iced_theme: Theme,
    strings: ScreenshotStrings,
    outputs: BTreeMap<u32, OutputSnapshot>,
    window_outputs: HashMap<iced::window::Id, u32>,
    cursor_positions: HashMap<iced::window::Id, Point>,
    active: Option<ActiveRequest>,
    queue: VecDeque<u64>,
    capture_tx: UnboundedSender<CaptureResult>,
    preview_tx: UnboundedSender<PreviewResult>,
    ui_slot: UiStateSlot,
    capture_slot: CaptureStateSlot,
    preview_slot: PreviewStateSlot,
}

impl OverlayApp {
    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            self.shell_events.listen().map(Message::Shell),
            iced::window::close_events().map(Message::WindowClosed),
            iced::window::close_requests().map(Message::CloseRequested),
            iced::event::listen_raw(raw_event_filter),
            Subscription::run_with(self.ui_slot.clone(), ui_command_stream),
            Subscription::run_with(self.preview_slot.clone(), preview_result_stream),
            Subscription::run_with(self.capture_slot.clone(), capture_result_stream),
        ])
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::NewLayerShell { .. } => Task::none(),
            Message::UiCommand(command) => self.handle_ui_command(command),
            Message::Shell(event) => self.handle_shell_event(event),
            Message::WindowClosed(window) => self.handle_window_closed(window),
            Message::CloseRequested(window) => self.handle_close_requested(window),
            Message::SelectArea(window) => self.handle_select_area(window),
            Message::FullScreen(window) => self.handle_full_screen(window),
            Message::CancelRequest(window) => self.handle_cancel_request(window),
            Message::Escape(window) => self.handle_cancel_request(window),
            Message::PointerPressed(window) => self.handle_pointer_pressed(window),
            Message::PointerMoved { window, position } => {
                self.handle_pointer_moved(window, position)
            }
            Message::PointerReleased(window) => self.handle_pointer_released(window),
            Message::PreviewFinished((id, frames)) => self.handle_preview_finished(id, frames),
            Message::CaptureFinished((id, outcome)) => self.handle_capture_finished(id, outcome),
        }
    }

    fn handle_ui_command(&mut self, command: UiCommand) -> Task<Message> {
        match command {
            UiCommand::Open(id) => {
                debug!(request_id = id, "overlay UI received open request");
                if !self.shared.is_pending(id) {
                    return Task::none();
                }
                self.queue.push_back(id);
                if self.active.is_none() {
                    self.activate_next()
                } else {
                    Task::none()
                }
            }
            UiCommand::Cancel(id) => self.cancel_request(id),
        }
    }

    fn cancel_request(&mut self, id: u64) -> Task<Message> {
        if let Some(index) = self.queue.iter().position(|queued| *queued == id) {
            self.queue.remove(index);
            return Task::none();
        }
        let Some(active) = self.active.as_mut() else {
            return Task::none();
        };
        if active.id != id {
            return Task::none();
        }
        active.cancelled = true;
        if matches!(
            active.stage,
            Stage::WaitingForOutputs | Stage::PreparingPreview
        ) {
            self.shared.complete_request(id, Outcome::Cancelled);
            self.active = None;
            return self.activate_next();
        }
        if matches!(active.stage, Stage::Interactive(_)) {
            self.begin_closing(PendingOutcome::Cancel)
        } else {
            Task::none()
        }
    }

    fn activate_next(&mut self) -> Task<Message> {
        if self.active.is_some() {
            return Task::none();
        }
        loop {
            let Some(id) = self.queue.pop_front() else {
                return Task::none();
            };
            if !self.shared.is_pending(id) {
                continue;
            }
            self.active = Some(ActiveRequest {
                id,
                windows: BTreeSet::new(),
                stage: Stage::WaitingForOutputs,
                previews: HashMap::new(),
                cancelled: false,
            });
            if self.outputs.is_empty() {
                return Task::none();
            }
            return self.begin_preview_capture();
        }
    }

    fn begin_preview_capture(&mut self) -> Task<Message> {
        let Some(active) = self.active.as_mut() else {
            return Task::none();
        };
        if !matches!(active.stage, Stage::WaitingForOutputs) {
            return Task::none();
        }
        if self.outputs.is_empty() {
            return Task::none();
        }
        let outputs: Vec<OutputSnapshot> = self.outputs.values().cloned().collect();
        active.previews.clear();
        active.stage = Stage::PreparingPreview;
        let request_id = active.id;
        self.spawn_preview(request_id, outputs);
        Task::none()
    }

    fn spawn_preview(&self, request_id: u64, outputs: Vec<OutputSnapshot>) {
        let sender = self.preview_tx.clone();
        let output_ids: Vec<u32> = outputs.iter().map(|output| output.id).collect();
        let spawn_result = std::thread::Builder::new()
            .name("foxycat-portal-preview".to_owned())
            .spawn(move || {
                let frames = outputs
                    .into_iter()
                    .map(|output| {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                            || -> Result<image_widget::Handle, String> {
                                let request = CaptureRequest {
                                    target: output.target(),
                                    region: None,
                                };
                                let image = capture_screenshot(&request)
                                    .map_err(|error| error.to_string())?;
                                Ok(image_widget::Handle::from_rgba(
                                    image.width,
                                    image.height,
                                    image.rgba,
                                ))
                            },
                        ))
                        .unwrap_or_else(|_| Err("screenshot preview worker panicked".to_owned()));
                        (output.id, result)
                    })
                    .collect();
                let _ = sender.unbounded_send((request_id, frames));
            });
        if let Err(error) = spawn_result {
            let frames = output_ids
                .into_iter()
                .map(|id| (id, Err(format!("failed to start preview capture: {error}"))))
                .collect();
            let _ = self.preview_tx.unbounded_send((request_id, frames));
        }
    }

    fn handle_preview_finished(
        &mut self,
        id: u64,
        frames: Vec<(u32, Result<image_widget::Handle, String>)>,
    ) -> Task<Message> {
        let valid = self.active.as_ref().is_some_and(|active| {
            active.id == id && matches!(active.stage, Stage::PreparingPreview)
        });
        if !valid {
            return Task::none();
        }
        if self.active.as_ref().is_some_and(|active| active.cancelled) {
            self.shared.complete_request(id, Outcome::Cancelled);
            self.active = None;
            return self.activate_next();
        }
        let mut error = None;
        if let Some(active) = self.active.as_mut() {
            if frames.is_empty() {
                error = Some("screenshot preview returned no outputs".to_owned());
            }
            for (output_id, result) in frames {
                match result {
                    Ok(handle) => {
                        active.previews.insert(output_id, handle);
                    }
                    Err(message) => {
                        error = Some(message);
                        break;
                    }
                }
            }
        }
        if let Some(message) = error {
            self.shared.complete_request(id, Outcome::Error(message));
            self.active = None;
            return self.activate_next();
        }
        if let Some(active) = self.active.as_mut() {
            active.stage = Stage::Interactive(Interaction::Chooser);
        }
        self.ensure_active_overlays()
    }

    fn ensure_active_overlays(&mut self) -> Task<Message> {
        let Some(active) = self.active.as_mut() else {
            return Task::none();
        };
        if !matches!(active.stage, Stage::Interactive(_)) {
            return Task::none();
        }
        let output_list: Vec<OutputSnapshot> = self.outputs.values().cloned().collect();
        let existing_outputs: Vec<u32> = active
            .windows
            .iter()
            .filter_map(|window| self.window_outputs.get(window).copied())
            .collect();
        if output_list.is_empty() {
            debug!(
                request_id = active.id,
                "no outputs known yet for active overlay request"
            );
        }
        let mut tasks = Vec::new();
        for output in output_list {
            if existing_outputs.contains(&output.id) {
                continue;
            }
            let settings = surfaces::overlay_layer(
                KeyboardInteractivity::Exclusive,
                foxycat_ui::shell::OutputOption::GlobalName(output.id),
            );
            let (window_id, task) = open_layer(settings);
            debug!(window = ?window_id, output_id = output.id, "requesting overlay layer surface");
            self.window_outputs.insert(window_id, output.id);
            active.windows.insert(window_id);
            tasks.push(task);
        }
        Task::batch(tasks)
    }

    fn handle_shell_event(&mut self, event: ShellEvent) -> Task<Message> {
        match event {
            ShellEvent::OutputAdded(output) => {
                debug!(output_id = output.id, name = ?output.name, "overlay UI output added");
                if let Some(snapshot) = OutputSnapshot::from_info(&output) {
                    self.outputs.insert(snapshot.id, snapshot);
                }
                if self
                    .active
                    .as_ref()
                    .is_some_and(|active| matches!(active.stage, Stage::WaitingForOutputs))
                {
                    self.begin_preview_capture()
                } else {
                    self.ensure_active_overlays()
                }
            }
            ShellEvent::OutputUpdated(output) => {
                if let Some(snapshot) = OutputSnapshot::from_info(&output) {
                    self.outputs.insert(snapshot.id, snapshot);
                }
                Task::none()
            }
            ShellEvent::OutputRemoved(output) => {
                self.outputs.remove(&output.id);
                let removed: Vec<iced::window::Id> = self
                    .window_outputs
                    .iter()
                    .filter_map(|(window, output_id)| (*output_id == output.id).then_some(*window))
                    .collect();
                Task::batch(removed.into_iter().map(iced::window::close))
            }
            ShellEvent::WindowOutputChanged { window, output } => {
                if let Some(output) = output
                    && self.window_outputs.contains_key(&window)
                    && let Some(snapshot) = OutputSnapshot::from_info(&output)
                {
                    let snapshot_id = snapshot.id;
                    self.outputs.insert(snapshot_id, snapshot);
                    self.window_outputs.insert(window, snapshot_id);
                }
                Task::none()
            }
            _ => Task::none(),
        }
    }

    fn handle_close_requested(&mut self, window: iced::window::Id) -> Task<Message> {
        let belongs_to_active = self
            .active
            .as_ref()
            .is_some_and(|active| active.windows.contains(&window));
        if belongs_to_active
            && self
                .active
                .as_ref()
                .is_some_and(|active| matches!(active.stage, Stage::Interactive(_)))
        {
            self.begin_closing(PendingOutcome::Cancel)
        } else {
            Task::none()
        }
    }

    fn handle_select_area(&mut self, window: iced::window::Id) -> Task<Message> {
        let Some(active) = self.active.as_mut() else {
            return Task::none();
        };
        if !active.windows.contains(&window) {
            return Task::none();
        }
        if let Stage::Interactive(Interaction::Chooser) = active.stage {
            active.stage = Stage::Interactive(Interaction::Area {
                drag_window: None,
                start: None,
                current: None,
            });
        }
        Task::none()
    }

    fn output_id_for_window(&self, window: iced::window::Id) -> Option<u32> {
        self.window_outputs.get(&window).copied()
    }

    fn target_for_window(&self, window: iced::window::Id) -> Result<OutputTarget, String> {
        let output = self
            .output_id_for_window(window)
            .and_then(|output_id| self.outputs.get(&output_id))
            .or_else(|| self.primary_output())
            .ok_or_else(|| "screenshot target output is unavailable".to_owned())?;
        Ok(output.target())
    }

    fn primary_output(&self) -> Option<&OutputSnapshot> {
        self.outputs
            .values()
            .find(|output| output.logical_position == (0, 0))
            .or_else(|| self.outputs.values().next())
    }

    fn handle_full_screen(&mut self, window: iced::window::Id) -> Task<Message> {
        let selected = self.active.as_ref().is_some_and(|active| {
            active.windows.contains(&window)
                && matches!(active.stage, Stage::Interactive(Interaction::Chooser))
        });
        if !selected {
            return Task::none();
        }
        match self.target_for_window(window) {
            Ok(target) => self.begin_closing(PendingOutcome::Capture(CaptureRequest {
                target,
                region: None,
            })),
            Err(message) => self.fail_active(message),
        }
    }

    fn handle_pointer_pressed(&mut self, window: iced::window::Id) -> Task<Message> {
        let Some(position) = self.cursor_positions.get(&window).copied() else {
            return Task::none();
        };
        let Some(active) = self.active.as_mut() else {
            return Task::none();
        };
        if !active.windows.contains(&window) {
            return Task::none();
        }
        let Stage::Interactive(Interaction::Area {
            drag_window,
            start,
            current,
        }) = &mut active.stage
        else {
            return Task::none();
        };
        *drag_window = Some(window);
        *start = Some((position.x, position.y));
        *current = Some((position.x, position.y));
        Task::none()
    }

    fn handle_pointer_moved(&mut self, window: iced::window::Id, position: Point) -> Task<Message> {
        self.cursor_positions.insert(window, position);
        if let Some(active) = self.active.as_mut()
            && active.windows.contains(&window)
            && let Stage::Interactive(Interaction::Area {
                drag_window,
                start,
                current,
            }) = &mut active.stage
            && *drag_window == Some(window)
            && start.is_some()
        {
            *current = Some((position.x, position.y));
        }
        Task::none()
    }

    fn handle_pointer_released(&mut self, window: iced::window::Id) -> Task<Message> {
        let Some(position) = self.cursor_positions.get(&window).copied() else {
            return Task::none();
        };
        enum Decision {
            Cancel,
            Capture(CaptureRequest),
        }
        let decision = {
            let Some(active) = self.active.as_mut() else {
                return Task::none();
            };
            if !active.windows.contains(&window) {
                return Task::none();
            }
            let Stage::Interactive(Interaction::Area {
                drag_window,
                start,
                current,
            }) = &mut active.stage
            else {
                return Task::none();
            };
            if *drag_window != Some(window) {
                return Task::none();
            }
            let Some(start_point) = *start else {
                return Task::none();
            };
            *current = Some((position.x, position.y));
            let Some(output_id) = self.output_id_for_window(window) else {
                return self.begin_closing(PendingOutcome::Cancel);
            };
            let Some(output) = self.outputs.get(&output_id) else {
                return self.begin_closing(PendingOutcome::Cancel);
            };
            let rect = Rect::from_drag(
                start_point,
                (position.x, position.y),
                output.logical_size.0,
                output.logical_size.1,
            );
            if rect.is_empty() {
                Decision::Cancel
            } else {
                Decision::Capture(CaptureRequest {
                    target: output.target(),
                    region: Some(rect),
                })
            }
        };
        match decision {
            Decision::Cancel => self.begin_closing(PendingOutcome::Cancel),
            Decision::Capture(request) => self.begin_closing(PendingOutcome::Capture(request)),
        }
    }

    fn fail_active(&mut self, message: String) -> Task<Message> {
        let Some(active) = self.active.as_ref() else {
            return Task::none();
        };
        let id = active.id;
        self.shared.complete_request(id, Outcome::Error(message));
        self.active = None;
        self.queue.retain(|queued| *queued != id);
        self.activate_next()
    }

    fn begin_closing(&mut self, pending: PendingOutcome) -> Task<Message> {
        let windows = {
            let Some(active) = self.active.as_mut() else {
                return Task::none();
            };
            if !matches!(active.stage, Stage::Interactive(_)) {
                return Task::none();
            }
            active.stage = Stage::Closing(pending);
            active.windows.iter().copied().collect::<Vec<_>>()
        };
        if windows.is_empty() {
            self.on_overlays_closed()
        } else {
            Task::batch(windows.into_iter().map(iced::window::close))
        }
    }

    fn handle_window_closed(&mut self, window: iced::window::Id) -> Task<Message> {
        debug!(window = ?window, "overlay window closed");
        self.window_outputs.remove(&window);
        self.cursor_positions.remove(&window);
        let should_finish = {
            let Some(active) = self.active.as_mut() else {
                return Task::none();
            };
            if !active.windows.remove(&window) {
                false
            } else {
                if let Stage::Interactive(Interaction::Area {
                    drag_window,
                    start,
                    current,
                }) = &mut active.stage
                    && *drag_window == Some(window)
                {
                    *drag_window = None;
                    *start = None;
                    *current = None;
                }
                active.windows.is_empty()
            }
        };
        if should_finish {
            self.on_overlays_closed()
        } else {
            Task::none()
        }
    }

    fn on_overlays_closed(&mut self) -> Task<Message> {
        enum Action {
            Wait,
            Fail(String),
            Cancel,
            Capture(CaptureRequest),
        }
        let action = {
            let Some(active) = self.active.as_mut() else {
                return Task::none();
            };
            if !active.windows.is_empty() {
                return Task::none();
            }
            let cancelled = active.cancelled;
            match &active.stage {
                Stage::WaitingForOutputs | Stage::PreparingPreview | Stage::Capturing => {
                    Action::Wait
                }
                Stage::Interactive(_) => {
                    let message = if self.outputs.is_empty() {
                        "no outputs are connected for screenshot capture".to_owned()
                    } else {
                        "screenshot overlay closed before making a selection".to_owned()
                    };
                    Action::Fail(message)
                }
                Stage::Closing(PendingOutcome::Cancel) => Action::Cancel,
                Stage::Closing(PendingOutcome::Capture(_)) if cancelled => Action::Cancel,
                Stage::Closing(PendingOutcome::Capture(_)) => {
                    let replaced = std::mem::replace(&mut active.stage, Stage::Capturing);
                    match replaced {
                        Stage::Closing(PendingOutcome::Capture(request)) => {
                            Action::Capture(request)
                        }
                        _ => Action::Wait,
                    }
                }
            }
        };
        match action {
            Action::Wait => Task::none(),
            Action::Fail(message) => {
                let id = self.active.as_ref().map(|active| active.id);
                if let Some(id) = id {
                    self.shared.complete_request(id, Outcome::Error(message));
                }
                self.active = None;
                self.activate_next()
            }
            Action::Cancel => {
                let id = self.active.as_ref().map(|active| active.id);
                if let Some(id) = id {
                    self.shared.complete_request(id, Outcome::Cancelled);
                }
                self.active = None;
                self.activate_next()
            }
            Action::Capture(request) => {
                if let Some(active) = self.active.as_ref() {
                    self.spawn_capture(active.id, request);
                }
                Task::none()
            }
        }
    }

    fn handle_cancel_request(&mut self, window: iced::window::Id) -> Task<Message> {
        let Some(active) = self.active.as_ref() else {
            return Task::none();
        };
        if !active.windows.contains(&window) {
            return Task::none();
        }
        let id = active.id;
        self.cancel_request(id)
    }

    fn spawn_capture(&self, id: u64, request: CaptureRequest) {
        let config = self.shared.config().screenshot.clone();
        let sender = self.capture_tx.clone();
        let spawn_result = std::thread::Builder::new()
            .name("foxycat-portal-capture".to_owned())
            .spawn(move || {
                // Give the UI connection an event-loop turn to flush and the
                // compositor time to remove the closed overlay surfaces before
                // the separate capture connection requests a frame.
                std::thread::sleep(Duration::from_millis(40));
                let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::screenshot::capture_encode_save(&request, &config)
                })) {
                    Ok(Ok(path)) => Outcome::Success(path),
                    Ok(Err(message)) => Outcome::Error(message),
                    Err(_) => Outcome::Error("screenshot capture worker panicked".to_owned()),
                };
                let _ = sender.unbounded_send((id, outcome));
            });
        if let Err(error) = spawn_result {
            let _ = self.capture_tx.unbounded_send((
                id,
                Outcome::Error(format!("failed to start capture task: {error}")),
            ));
        }
    }

    fn handle_capture_finished(&mut self, id: u64, outcome: Outcome) -> Task<Message> {
        let is_current = self
            .active
            .as_ref()
            .is_some_and(|active| active.id == id && matches!(active.stage, Stage::Capturing));
        if !is_current {
            return Task::none();
        }
        self.shared.complete_request(id, outcome);
        self.active = None;
        self.activate_next()
    }

    fn view(&self, window: iced::window::Id) -> Element<'_, Message> {
        let Some(active) = self.active.as_ref() else {
            return empty_view();
        };
        if !active.windows.contains(&window) {
            return empty_view();
        }
        match &active.stage {
            Stage::Interactive(Interaction::Area { .. }) => self.area_view(window),
            Stage::Interactive(Interaction::Chooser) => {
                let preview = self.preview_layer(window);
                let background = if let Some(preview) = preview {
                    let scrim = scrim_block(
                        &self.tokens,
                        Length::Fill,
                        Length::Fill,
                        Space::new().into(),
                    );
                    stack([preview, scrim])
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .into()
                } else {
                    scrim_block(
                        &self.tokens,
                        Length::Fill,
                        Length::Fill,
                        Space::new().into(),
                    )
                };
                let card = self.chooser_card(window);
                stack([background, card])
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into()
            }
            Stage::WaitingForOutputs
            | Stage::PreparingPreview
            | Stage::Closing(_)
            | Stage::Capturing => empty_view(),
        }
    }

    fn preview_layer(&self, window: iced::window::Id) -> Option<Element<'_, Message>> {
        let active = self.active.as_ref()?;
        let output_id = self.output_id_for_window(window)?;
        let handle = active.previews.get(&output_id)?;
        Some(
            image_widget(handle.clone())
                .width(Length::Fill)
                .height(Length::Fill)
                .content_fit(ContentFit::Fill)
                .into(),
        )
    }

    fn output_logical_size_for_window(&self, window: iced::window::Id) -> Option<(i32, i32)> {
        let output_id = self.output_id_for_window(window)?;
        self.outputs
            .get(&output_id)
            .map(|output| output.logical_size)
    }

    fn selection_preview(&self, window: iced::window::Id) -> Option<Rect> {
        let active = self.active.as_ref()?;
        let Stage::Interactive(Interaction::Area {
            drag_window: Some(drag_window),
            start: Some(start),
            current: Some(current),
        }) = &active.stage
        else {
            return None;
        };
        if *drag_window != window {
            return None;
        }
        let (logical_width, logical_height) = self.output_logical_size_for_window(window)?;
        let rect = Rect::from_drag(*start, *current, logical_width, logical_height);
        (!rect.is_empty()).then_some(rect)
    }

    fn area_view(&self, window: iced::window::Id) -> Element<'_, Message> {
        let preview = self.preview_layer(window);
        let has_preview = preview.is_some();
        let image_layer: Element<'_, Message> = preview.unwrap_or_else(|| {
            scrim_block(
                &self.tokens,
                Length::Fill,
                Length::Fill,
                Space::new().into(),
            )
        });

        let base: Element<'_, Message> =
            if let (Some(rect), Some((logical_width, logical_height))) = (
                self.selection_preview(window),
                self.output_logical_size_for_window(window),
            ) {
                let mut rows: Vec<Element<'_, Message>> = Vec::new();
                if rect.y > 0 {
                    rows.push(scrim_block(
                        &self.tokens,
                        Length::Fill,
                        Length::Fixed(rect.y as f32),
                        Space::new().into(),
                    ));
                }
                let mut middle: Vec<Element<'_, Message>> = Vec::new();
                if rect.x > 0 {
                    middle.push(scrim_block(
                        &self.tokens,
                        Length::Fixed(rect.x as f32),
                        Length::Fill,
                        Space::new().into(),
                    ));
                }
                middle.push(selection_block(&self.tokens, rect.width, rect.height));
                let right = logical_width - (rect.x + rect.width);
                if right > 0 {
                    middle.push(scrim_block(
                        &self.tokens,
                        Length::Fixed(right as f32),
                        Length::Fill,
                        Space::new().into(),
                    ));
                }
                rows.push(
                    row(middle)
                        .width(Length::Fill)
                        .height(Length::Fixed(rect.height as f32))
                        .into(),
                );
                let bottom = logical_height - (rect.y + rect.height);
                if bottom > 0 {
                    rows.push(scrim_block(
                        &self.tokens,
                        Length::Fill,
                        Length::Fixed(bottom as f32),
                        Space::new().into(),
                    ));
                }
                let positioned: Element<'_, Message> =
                    column(rows).width(Length::Fill).height(Length::Fill).into();
                stack([image_layer, positioned])
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into()
            } else if has_preview {
                let scrim = scrim_block(
                    &self.tokens,
                    Length::Fill,
                    Length::Fill,
                    Space::new().into(),
                );
                stack([image_layer, scrim])
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into()
            } else {
                image_layer
            };

        let hint_text = text(self.strings.area_hint)
            .size(self.tokens.typography.font_size_body)
            .font(style::ui_font(&self.tokens));
        let hint_layer = container(hint_text)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(iced::alignment::Vertical::Top)
            .padding([self.tokens.spacing.xl, self.tokens.spacing.large])
            .into();
        let layered: Element<'_, Message> = stack([base, hint_layer])
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        mouse_area(layered)
            .on_press(Message::PointerPressed(window))
            .on_move(move |position| Message::PointerMoved { window, position })
            .interaction(mouse::Interaction::Crosshair)
            .into()
    }

    fn chooser_card(&self, window: iced::window::Id) -> Element<'_, Message> {
        let tokens = &self.tokens;
        let body_size = tokens.typography.font_size_body;
        let spacing = &tokens.spacing;

        let title = text(self.strings.title)
            .size(tokens.typography.font_size_title)
            .font(style::ui_font(tokens));

        let select_icon = icons::icon_from(tokens, |icons| &icons.search)
            .width(18)
            .height(18);
        let select_content = row![select_icon, text(self.strings.select_area).size(body_size)]
            .spacing(spacing.medium)
            .align_y(Alignment::Center);
        let select_tokens = tokens.clone();
        let select_button = button(select_content)
            .on_press(Message::SelectArea(window))
            .padding([spacing.medium, spacing.large])
            .width(Length::Fill)
            .style(move |_, status| style::secondary_button(&select_tokens, status));

        let full_tokens = tokens.clone();
        let full_button = button(text(self.strings.full_screen).size(body_size))
            .on_press(Message::FullScreen(window))
            .padding([spacing.medium, spacing.large])
            .width(Length::Fill)
            .style(move |_, status| style::primary_button(&full_tokens, status));

        let cancel_icon = icons::icon_from(tokens, |icons| &icons.close)
            .width(18)
            .height(18);
        let cancel_content = row![cancel_icon, text(self.strings.cancel).size(body_size)]
            .spacing(spacing.medium)
            .align_y(Alignment::Center);
        let cancel_tokens = tokens.clone();
        let cancel_button = button(cancel_content)
            .on_press(Message::CancelRequest(window))
            .padding([spacing.medium, spacing.large])
            .width(Length::Fill)
            .style(move |_, status| style::secondary_button(&cancel_tokens, status));

        let surface_tokens = tokens.clone();
        let card = container(
            column![title, select_button, full_button, cancel_button]
                .spacing(spacing.medium)
                .width(Length::Fill),
        )
        .padding(spacing.large)
        .width(Length::Fixed(340.0))
        .style(move |_| style::surface(&surface_tokens));

        let card_layer = container(card)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill);
        card_layer.into()
    }
}

fn empty_view<'a>() -> Element<'a, Message> {
    container(column![])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn scrim_block<'a>(
    tokens: &FoxyTheme,
    width: Length,
    height: Length,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    let style_tokens = tokens.clone();
    container(content)
        .width(width)
        .height(height)
        .style(move |_| style::scrim(&style_tokens))
        .into()
}

fn selection_block(tokens: &FoxyTheme, width: i32, height: i32) -> Element<'static, Message> {
    let border_color = style::to_iced_color(tokens.colors.secondary);
    let radius = tokens.radii.small;
    container(Space::new())
        .width(Length::Fixed(width as f32))
        .height(Length::Fixed(height as f32))
        .style(move |_| iced::widget::container::Style {
            text_color: None,
            background: None,
            border: Border {
                color: border_color,
                width: 2.0,
                radius: radius.into(),
            },
            shadow: Default::default(),
            snap: false,
        })
        .into()
}

/// Runs the iced overlay daemon on the current thread. Called only from the
/// lazily spawned UI thread in `service::ServiceShared`.
pub fn run_ui(
    shared: Arc<ServiceShared>,
    ui_receiver: UnboundedReceiver<UiCommand>,
) -> Result<(), String> {
    let (shell_broadcast, shell_events) = channel();
    let (capture_tx, capture_rx) = iced::futures::channel::mpsc::unbounded();
    let (preview_tx, preview_rx) = iced::futures::channel::mpsc::unbounded();
    let ui_slot = UiStateSlot(Arc::new(Mutex::new(Some(ui_receiver))));
    let capture_slot = CaptureStateSlot(Arc::new(Mutex::new(Some(capture_rx))));
    let preview_slot = PreviewStateSlot(Arc::new(Mutex::new(Some(preview_rx))));
    let tokens = FoxyTheme::default();
    let iced_theme = style::iced_theme(&tokens);
    let strings = ScreenshotStrings::for_locale(current_locale());

    let boot = move || {
        let state = OverlayApp {
            shared: Arc::clone(&shared),
            shell_events: shell_events.clone(),
            tokens: tokens.clone(),
            iced_theme: iced_theme.clone(),
            strings,
            outputs: BTreeMap::new(),
            window_outputs: HashMap::new(),
            cursor_positions: HashMap::new(),
            active: None,
            queue: VecDeque::new(),
            capture_tx: capture_tx.clone(),
            preview_tx: preview_tx.clone(),
            ui_slot: ui_slot.clone(),
            capture_slot: capture_slot.clone(),
            preview_slot: preview_slot.clone(),
        };
        (state, Task::none())
    };

    debug!("starting overlay UI runtime");
    daemon(boot, "foxycat-portal", OverlayApp::update, OverlayApp::view)
        .theme(|state: &OverlayApp, _: iced::window::Id| state.iced_theme.clone())
        .style(|state: &OverlayApp, _: &Theme| iced::theme::Style {
            background_color: Color::TRANSPARENT,
            text_color: style::to_iced_color(state.tokens.colors.text),
        })
        .subscription(OverlayApp::subscription)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PortalConfig;
    use crate::locale::ScreenshotStrings;

    fn test_app(stage: Stage, window: iced::window::Id, output_id: u32) -> OverlayApp {
        let shared = Arc::new(ServiceShared::new(PortalConfig::default()));
        let (_shell_tx, shell_events) = channel();
        let (capture_tx, _capture_rx) = iced::futures::channel::mpsc::unbounded();
        let (preview_tx, _preview_rx) = iced::futures::channel::mpsc::unbounded();
        let tokens = FoxyTheme::default();
        let iced_theme = style::iced_theme(&tokens);
        let mut outputs = BTreeMap::new();
        outputs.insert(
            output_id,
            OutputSnapshot {
                id: output_id,
                name: Some("DP-1".to_owned()),
                description: Some("Test Display".to_owned()),
                logical_position: (0, 0),
                logical_size: (640, 350),
                scale_factor: 1,
                transform: crate::geometry::Transform::Flipped180,
                model: "Test".to_owned(),
                make: "Foxy".to_owned(),
            },
        );
        let mut window_outputs = HashMap::new();
        window_outputs.insert(window, output_id);
        OverlayApp {
            shared,
            shell_events,
            tokens,
            iced_theme,
            strings: ScreenshotStrings::for_locale(crate::locale::Locale::En),
            outputs,
            window_outputs,
            cursor_positions: HashMap::new(),
            active: Some(ActiveRequest {
                id: 42,
                windows: BTreeSet::from([window]),
                stage,
                previews: HashMap::new(),
                cancelled: false,
            }),
            queue: VecDeque::new(),
            capture_tx,
            preview_tx,
            ui_slot: UiStateSlot(Arc::new(Mutex::new(None))),
            capture_slot: CaptureStateSlot(Arc::new(Mutex::new(None))),
            preview_slot: PreviewStateSlot(Arc::new(Mutex::new(None))),
        }
    }

    fn area_stage() -> Stage {
        Stage::Interactive(Interaction::Area {
            drag_window: None,
            start: None,
            current: None,
        })
    }

    /// REQ: FR-PORTAL-013 — Select Area drag produces a logical capture region
    /// mapped to the overlay's output, and releasing cancels on zero size.
    #[test]
    fn area_drag_records_clamped_selection_or_cancels() {
        let window = iced::window::Id::unique();
        let mut app = test_app(area_stage(), window, 7);
        app.cursor_positions.insert(window, Point::new(100.0, 50.0));
        let _ = app.handle_pointer_pressed(window);
        let _ = app.handle_pointer_moved(window, Point::new(130.0, 90.0));
        let _ = app.handle_pointer_released(window);
        match app.active.as_ref().unwrap().stage {
            Stage::Closing(PendingOutcome::Capture(ref request)) => {
                assert_eq!(request.region, Some(Rect::new(100, 50, 30, 40)));
                assert_eq!(request.target.name.as_deref(), Some("DP-1"));
                assert_eq!(request.target.logical_size, (640, 350));
                assert_eq!(
                    request.target.transform,
                    crate::geometry::Transform::Flipped180
                );
            }
            ref other => panic!("expected capture request, got {other:?}"),
        }

        let mut app = test_app(area_stage(), window, 7);
        app.cursor_positions
            .insert(window, Point::new(600.0, 300.0));
        let _ = app.handle_pointer_pressed(window);
        let _ = app.handle_pointer_moved(window, Point::new(1000.0, 1000.0));
        let _ = app.handle_pointer_released(window);
        match app.active.as_ref().unwrap().stage {
            Stage::Closing(PendingOutcome::Capture(ref request)) => {
                assert_eq!(request.region, Some(Rect::new(600, 300, 40, 50)));
            }
            ref other => panic!("expected capture request, got {other:?}"),
        }

        let mut app = test_app(area_stage(), window, 7);
        app.cursor_positions.insert(window, Point::new(50.0, 50.0));
        let _ = app.handle_pointer_pressed(window);
        let _ = app.handle_pointer_released(window);
        assert!(!app.active.as_ref().unwrap().cancelled);
        assert!(matches!(
            app.active.as_ref().unwrap().stage,
            Stage::Closing(PendingOutcome::Cancel)
        ));
    }

    /// REQ: FR-PORTAL-013 — Full Screen captures the overlay's output,
    /// Escape/Cancel returns cancelled, and missing pointer output falls back
    /// to the primary origin output.
    #[test]
    fn full_screen_cancel_and_primary_fallback() {
        let window = iced::window::Id::unique();
        let mut app = test_app(Stage::Interactive(Interaction::Chooser), window, 7);
        let _ = app.handle_full_screen(window);
        match app.active.as_ref().unwrap().stage {
            Stage::Closing(PendingOutcome::Capture(ref request)) => {
                assert_eq!(request.region, None);
                assert_eq!(request.target.name.as_deref(), Some("DP-1"));
            }
            ref other => panic!("expected full capture, got {other:?}"),
        }

        let mut app = test_app(Stage::Interactive(Interaction::Chooser), window, 7);
        let _ = app.handle_cancel_request(window);
        assert!(app.active.as_ref().unwrap().cancelled);
        assert!(matches!(
            app.active.as_ref().unwrap().stage,
            Stage::Closing(PendingOutcome::Cancel)
        ));

        let mut app = test_app(Stage::Interactive(Interaction::Chooser), window, 7);
        app.outputs.insert(
            9,
            OutputSnapshot {
                id: 9,
                name: Some("HDMI-A-1".to_owned()),
                description: None,
                logical_position: (640, 0),
                logical_size: (1920, 1080),
                scale_factor: 1,
                transform: crate::geometry::Transform::Normal,
                model: "Other".to_owned(),
                make: "Foxy".to_owned(),
            },
        );
        app.window_outputs.clear();
        assert_eq!(
            app.target_for_window(window).unwrap().name.as_deref(),
            Some("DP-1")
        );
    }

    /// REQ: FR-PORTAL-003, FR-PORTAL-013 — overlay surfaces are requested on
    /// every connected output (per-output layer-shell surfaces).
    #[test]
    fn creates_overlays_on_all_outputs() {
        let window = iced::window::Id::unique();
        let mut app = test_app(Stage::Interactive(Interaction::Chooser), window, 7);
        app.active.as_mut().unwrap().windows.clear();
        app.window_outputs.clear();
        app.outputs.insert(
            9,
            OutputSnapshot {
                id: 9,
                name: Some("HDMI-A-1".to_owned()),
                description: None,
                logical_position: (640, 0),
                logical_size: (1920, 1080),
                scale_factor: 1,
                transform: crate::geometry::Transform::Normal,
                model: "Other".to_owned(),
                make: "Foxy".to_owned(),
            },
        );
        let _ = app.ensure_active_overlays();
        let outputs: BTreeSet<u32> = app.window_outputs.values().copied().collect();
        assert_eq!(outputs, BTreeSet::from([7, 9]));
        assert_eq!(app.active.as_ref().unwrap().windows.len(), 2);
    }

    /// REQ: FR-PORTAL-013 — a completed preview installs the per-output frame
    /// and switches the request to the interactive chooser before surfaces
    /// are created; failures complete the request with portal error outcome.
    #[test]
    fn preview_completion_and_failure_drive_overlay_state() {
        let window = iced::window::Id::unique();
        let mut app = test_app(Stage::PreparingPreview, window, 7);
        app.active.as_mut().unwrap().windows.clear();
        app.window_outputs.clear();
        let handle = image_widget::Handle::from_rgba(1, 1, vec![255, 138, 31, 255]);
        let _ = app.handle_preview_finished(42, vec![(7, Ok(handle))]);
        let active = app.active.as_ref().unwrap();
        assert!(matches!(
            active.stage,
            Stage::Interactive(Interaction::Chooser)
        ));
        assert!(active.previews.contains_key(&7));
        assert_eq!(active.windows.len(), 1);

        let mut app = test_app(Stage::PreparingPreview, window, 7);
        let (id, mut rx) = app.shared.create_request();
        app.active.as_mut().unwrap().id = id;
        let _ = app.handle_preview_finished(id, vec![(7, Err("preview failed".to_owned()))]);
        assert!(app.active.is_none());
        assert_eq!(
            futures::executor::block_on(&mut rx),
            Ok(Outcome::Error("preview failed".to_owned()))
        );
    }

    /// REQ: FR-PORTAL-002, FR-PORTAL-013 — requesting cancellation while the
    /// preview is still being captured resolves the portal request as
    /// cancelled without ever creating overlay surfaces.
    #[test]
    fn preview_cancellation_resolves_pending_request() {
        let window = iced::window::Id::unique();
        let mut app = test_app(Stage::PreparingPreview, window, 7);
        let (id, mut rx) = app.shared.create_request();
        app.active.as_mut().unwrap().id = id;
        let _ = app.cancel_request(id);
        assert!(app.active.is_none());
        assert_eq!(futures::executor::block_on(&mut rx), Ok(Outcome::Cancelled));
    }

    /// REQ: FR-PORTAL-003, FR-PORTAL-013 — custom messages convert into
    /// foxycat-ui layer-shell actions while ordinary messages pass through.
    #[test]
    fn layer_shell_actions_convert() {
        let settings = surfaces::overlay_layer(
            KeyboardInteractivity::Exclusive,
            foxycat_ui::shell::OutputOption::Active,
        );
        let id = iced::window::Id::unique();
        let action: ExWlShellCustomActionWithId = Message::NewLayerShell {
            settings: settings.clone(),
            id,
        }
        .try_into()
        .unwrap();
        assert!(format!("{action:?}").contains("NewLayerShell"));

        assert!(
            <Message as TryInto<ExWlShellCustomActionWithId>>::try_into(Message::CancelRequest(id))
                .is_err()
        );
    }
}
