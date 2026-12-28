//! iced dialog UI for FileChooser and Access (`SPEC-PORTAL-001`
//! FR-PORTAL-003/005/009/010/011).
//!
//! Runs lazily on a background iced daemon thread and opens one normal
//! xdg-shell toplevel per request with `app_id = "foxycat-portal"` and
//! server-side decorations requested. Multiple dialogs can be active at once;
//! directory listings are done on worker threads and large lists are
//! virtualized to the visible viewport.

use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use foxycat_ui::iced::futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use foxycat_ui::iced::futures::{StreamExt, stream::BoxStream};
use foxycat_ui::iced::keyboard::{Event as KeyboardEvent, Key, Modifiers, key::Named};
use foxycat_ui::iced::widget::operation;
use foxycat_ui::iced::widget::scrollable::AbsoluteOffset;
use foxycat_ui::iced::widget::{
    Space, button, checkbox, column, container, pick_list as pick_list_widget, row, scrollable,
    text, text_input,
};
use foxycat_ui::iced::{
    self, Alignment, Background, Border, Element, Length, Subscription, Task, Theme,
};
use foxycat_ui::shell::{
    ExWlSettings, ExWlShellCustomAction, ExWlShellCustomActionWithId, IcedXdgWindowSettings,
    LayerShellSettings, PixelSize, StartMode, channel, daemon,
};
use foxycat_ui::theme::Theme as FoxyTheme;
use foxycat_ui::{icons, style};
use tracing::{debug, warn};

use crate::access::{AccessDialogModel, access_result};
use crate::choices::ChoiceGroup;
use crate::dialog_service::{
    AccessTask, DialogCommand, DialogCoordinator, DialogResult, FileChooserTask,
};
use crate::file_chooser::{
    ConfirmOutcome, FileChooserMode, FileChooserModel, FileEntry, Place, PlaceKind,
    build_success_results, list_directory, resolve_places,
};
use crate::locale::{DialogStrings, Locale, current_locale};

const ROW_HEIGHT: f32 = 34.0;
const LIST_OVERSCAN: usize = 2;

#[derive(Clone)]
struct CommandSlot(Arc<Mutex<Option<UnboundedReceiver<DialogCommand>>>>);

impl Hash for CommandSlot {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

#[derive(Debug, Clone)]
struct ListingResult {
    window: iced::window::Id,
    generation: u64,
    path: PathBuf,
    result: Result<Vec<FileEntry>, String>,
}

type ListingChannelResult = ListingResult;

#[derive(Clone)]
struct ListingSlot(Arc<Mutex<Option<UnboundedReceiver<ListingChannelResult>>>>);

impl Hash for ListingSlot {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FilterChoice {
    index: usize,
    label: String,
}

impl fmt::Display for FilterChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChoiceItem {
    id: String,
    label: String,
}

impl fmt::Display for ChoiceItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileFocus {
    Sidebar,
    Location,
    List,
    Filename,
    Filter,
    Accept,
    Cancel,
}

#[derive(Debug, Clone)]
enum Message {
    NewXdgWindow {
        settings: IcedXdgWindowSettings,
        id: iced::window::Id,
    },
    Command(DialogCommand),
    ListingDone(ListingResult),
    WindowClosed(iced::window::Id),
    CloseRequested(iced::window::Id),
    KeyPressed {
        window: iced::window::Id,
        key: Key,
        modifiers: Modifiers,
    },
    ModifiersChanged(Modifiers),
    FileNavigate {
        window: iced::window::Id,
        path: PathBuf,
    },
    FileNavigateUp {
        window: iced::window::Id,
    },
    FilePlace {
        window: iced::window::Id,
        path: PathBuf,
    },
    FileLocationEdited {
        window: iced::window::Id,
        text: String,
    },
    FileLocationSubmitted {
        window: iced::window::Id,
    },
    FileLocationToggle {
        window: iced::window::Id,
    },
    FileHiddenToggled {
        window: iced::window::Id,
        show_hidden: bool,
    },
    FileFilterSelected {
        window: iced::window::Id,
        index: usize,
    },
    FileRowClicked {
        window: iced::window::Id,
        index: usize,
    },
    FileFilenameEdited {
        window: iced::window::Id,
        text: String,
    },
    FileChoiceSelected {
        window: iced::window::Id,
        id: String,
        value: String,
    },
    FileScrolled {
        window: iced::window::Id,
        offset_y: f32,
        viewport_height: f32,
    },
    FileConfirm {
        window: iced::window::Id,
    },
    FileCancel {
        window: iced::window::Id,
    },
    FileReplaceCancel {
        window: iced::window::Id,
    },
    FileReplaceConfirm {
        window: iced::window::Id,
    },
    AccessGrant {
        window: iced::window::Id,
    },
    AccessDeny {
        window: iced::window::Id,
    },
    AccessChoiceSelected {
        window: iced::window::Id,
        id: String,
        value: String,
    },
}

impl TryInto<ExWlShellCustomActionWithId> for Message {
    type Error = Message;

    fn try_into(self) -> Result<ExWlShellCustomActionWithId, Self::Error> {
        match self {
            Self::NewXdgWindow { settings, id } => Ok(ExWlShellCustomActionWithId::new(
                None,
                ExWlShellCustomAction::NewBaseWindow { settings, id },
            )),
            other => Err(other),
        }
    }
}

struct FileChooserUi {
    request_id: u64,
    title: String,
    model: FileChooserModel,
    focus: FileFocus,
    location_input_id: iced::widget::Id,
    filename_input_id: iced::widget::Id,
    scroll_id: iced::widget::Id,
    viewport_height: f32,
}

impl FileChooserUi {
    fn focus_order(&self) -> Vec<FileFocus> {
        let mut order = vec![FileFocus::Sidebar, FileFocus::Location, FileFocus::List];
        if self.model.mode == FileChooserMode::Save {
            order.push(FileFocus::Filename);
        }
        if !self.model.options.filters.is_empty() {
            order.push(FileFocus::Filter);
        }
        order.push(FileFocus::Accept);
        order.push(FileFocus::Cancel);
        order
    }

    fn cycle_focus(&mut self, reverse: bool) -> Vec<Task<Message>> {
        let order = self.focus_order();
        let position = order
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(0);
        let next = if reverse {
            if position == 0 {
                order.len() - 1
            } else {
                position - 1
            }
        } else {
            (position + 1) % order.len()
        };
        self.focus = order[next];
        let mut tasks = Vec::new();
        if self.focus == FileFocus::Location {
            self.model.location_editing = true;
            tasks.push(operation::focus(self.location_input_id.clone()));
        } else {
            if self.model.location_editing {
                self.model.remember_current_location();
            }
            self.model.location_editing = false;
        }
        if self.focus == FileFocus::Filename {
            tasks.push(operation::focus(self.filename_input_id.clone()));
        }
        tasks
    }
}

struct AccessUi {
    request_id: u64,
    title: String,
    model: AccessDialogModel,
}

enum DialogWindow {
    File(Box<FileChooserUi>),
    Access(Box<AccessUi>),
}

impl DialogWindow {
    fn request_id(&self) -> u64 {
        match self {
            Self::File(ui) => ui.request_id,
            Self::Access(ui) => ui.request_id,
        }
    }
}

struct DialogApp {
    coordinator: Arc<DialogCoordinator>,
    tokens: FoxyTheme,
    iced_theme: Theme,
    locale: Locale,
    strings: DialogStrings,
    windows: HashMap<iced::window::Id, DialogWindow>,
    requests: HashMap<u64, iced::window::Id>,
    listing_tx: UnboundedSender<ListingChannelResult>,
    command_slot: CommandSlot,
    listing_slot: ListingSlot,
    modifiers: Modifiers,
    places: Vec<Place>,
}

enum PendingAction {
    None,
    CancelDialog,
    FileConfirm,
    FileReplaceCancel,
    FileReplaceConfirm,
    AccessDeny,
    AccessGrant,
}

fn raw_event_filter(
    event: iced::Event,
    _status: iced::event::Status,
    window: iced::window::Id,
) -> Option<Message> {
    match event {
        iced::Event::Keyboard(KeyboardEvent::KeyPressed { key, modifiers, .. }) => {
            Some(Message::KeyPressed {
                window,
                key,
                modifiers,
            })
        }
        iced::Event::Keyboard(KeyboardEvent::ModifiersChanged(modifiers)) => {
            Some(Message::ModifiersChanged(modifiers))
        }
        _ => None,
    }
}

fn command_stream(slot: &CommandSlot) -> BoxStream<'static, Message> {
    let receiver = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    futures::stream::unfold(receiver, |receiver| async move {
        let mut receiver = receiver?;
        let command = receiver.next().await?;
        Some((Message::Command(command), Some(receiver)))
    })
    .boxed()
}

fn listing_stream(slot: &ListingSlot) -> BoxStream<'static, Message> {
    let receiver = slot.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    futures::stream::unfold(receiver, |receiver| async move {
        let mut receiver = receiver?;
        let result = receiver.next().await?;
        Some((Message::ListingDone(result), Some(receiver)))
    })
    .boxed()
}

impl DialogApp {
    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            iced::window::close_events().map(Message::WindowClosed),
            iced::window::close_requests().map(Message::CloseRequested),
            iced::event::listen_raw(raw_event_filter),
            Subscription::run_with(self.command_slot.clone(), command_stream),
            Subscription::run_with(self.listing_slot.clone(), listing_stream),
        ])
    }

    fn window_title(&self, window: iced::window::Id) -> Option<String> {
        self.windows.get(&window).map(|state| match state {
            DialogWindow::File(ui) => ui.title.clone(),
            DialogWindow::Access(ui) => ui.title.clone(),
        })
    }

    fn open_window_task(&self, window: iced::window::Id, width: u32, height: u32) -> Task<Message> {
        Task::done(Message::NewXdgWindow {
            settings: IcedXdgWindowSettings {
                size: Some(PixelSize::px(width, height)),
                client_side_decorations: false,
                app_id: Some("foxycat-portal".to_owned()),
                ..Default::default()
            },
            id: window,
        })
    }

    fn spawn_listing(&self, window: iced::window::Id, generation: u64, path: PathBuf) {
        let sender = self.listing_tx.clone();
        let thread_path = path.clone();
        let spawn_result = std::thread::Builder::new()
            .name("foxycat-portal-listdir".to_owned())
            .spawn(move || {
                let result = list_directory(&thread_path);
                let _ = sender.unbounded_send(ListingResult {
                    window,
                    generation,
                    path: thread_path,
                    result,
                });
            });
        if let Err(error) = spawn_result {
            let _ = self.listing_tx.unbounded_send(ListingResult {
                window,
                generation,
                path,
                result: Err(format!("failed to start directory listing worker: {error}")),
            });
        }
    }

    fn begin_navigation(&mut self, window: iced::window::Id, path: PathBuf) -> Task<Message> {
        if !path.is_absolute() || !path.is_dir() {
            if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                ui.model.location_error = Some(ui.model.strings.invalid_location.to_owned());
            }
            return Task::none();
        }
        let request = if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
            let generation = ui.model.begin_navigation(path.clone());
            ui.focus = FileFocus::List;
            ui.model.location_editing = false;
            ui.model.location_error = None;
            Some((generation, path))
        } else {
            None
        };
        if let Some((generation, path)) = request {
            self.spawn_listing(window, generation, path);
        }
        Task::none()
    }

    fn scroll_to_row(&self, window: iced::window::Id, row: usize) -> Task<Message> {
        let Some(DialogWindow::File(ui)) = self.windows.get(&window) else {
            return Task::none();
        };
        operation::scroll_to(
            ui.scroll_id.clone(),
            AbsoluteOffset {
                x: Some(0.0),
                y: Some(row as f32 * ROW_HEIGHT),
            },
        )
    }

    fn scroll_to_top(&self, window: iced::window::Id) -> Task<Message> {
        let Some(DialogWindow::File(ui)) = self.windows.get(&window) else {
            return Task::none();
        };
        operation::scroll_to(
            ui.scroll_id.clone(),
            AbsoluteOffset {
                x: Some(0.0),
                y: Some(0.0),
            },
        )
    }

    fn complete_window(&mut self, window: iced::window::Id, result: DialogResult) -> Task<Message> {
        if let Some(state) = self.windows.remove(&window) {
            let request_id = state.request_id();
            self.requests.remove(&request_id);
            self.coordinator.complete_request(request_id, result);
            iced::window::close(window)
        } else {
            Task::none()
        }
    }

    fn finish_file_success(
        &mut self,
        window: iced::window::Id,
        paths: &[PathBuf],
    ) -> Task<Message> {
        let Some(DialogWindow::File(ui)) = self.windows.get(&window) else {
            return Task::none();
        };
        let results = match build_success_results(&ui.model, paths) {
            Ok(results) => results,
            Err(_) => {
                return self.complete_window(window, DialogResult::error());
            }
        };
        let directory = paths
            .first()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
            .filter(|directory| directory.is_dir())
            .unwrap_or_else(|| ui.model.current_dir.clone());
        if self
            .coordinator
            .state_store()
            .save_last_file_chooser_dir(&directory)
            .is_err()
        {
            warn!("could not persist last file-chooser directory");
        }
        self.complete_window(window, DialogResult::success(results))
    }

    fn confirm_file(&mut self, window: iced::window::Id) -> Task<Message> {
        let outcome = match self.windows.get_mut(&window) {
            Some(DialogWindow::File(ui)) => ui.model.confirm(),
            _ => return Task::none(),
        };
        match outcome {
            ConfirmOutcome::NoSelection | ConfirmOutcome::NeedReplace { .. } => Task::none(),
            ConfirmOutcome::Error(_) => Task::none(),
            ConfirmOutcome::Open { paths } => self.finish_file_success(window, &paths),
            ConfirmOutcome::Saved { path, .. } => {
                self.finish_file_success(window, std::slice::from_ref(&path))
            }
        }
    }

    fn confirm_replace_file(&mut self, window: iced::window::Id) -> Task<Message> {
        let outcome = match self.windows.get_mut(&window) {
            Some(DialogWindow::File(ui)) => ui.model.confirm_replace(),
            _ => return Task::none(),
        };
        match outcome {
            ConfirmOutcome::Saved { path, .. } => {
                self.finish_file_success(window, std::slice::from_ref(&path))
            }
            _ => Task::none(),
        }
    }

    fn access_decision(&mut self, window: iced::window::Id, granted: bool) -> Task<Message> {
        let result = match self.windows.get(&window) {
            Some(DialogWindow::Access(ui)) => access_result(&ui.model, granted),
            _ => return Task::none(),
        };
        match result {
            Ok((response, results)) => {
                self.complete_window(window, DialogResult { response, results })
            }
            Err(_) => self.complete_window(window, DialogResult::error()),
        }
    }

    fn open_task(&mut self, task: impl Into<OpenTask>) -> Task<Message> {
        let task: OpenTask = task.into();
        let window = iced::window::Id::unique();
        let title = match &task.kind {
            OpenTaskKind::File {
                id,
                mode,
                title,
                options,
                initial_dir,
                show_hidden,
            } => {
                let model = FileChooserModel::new(
                    *mode,
                    options.clone(),
                    initial_dir.clone(),
                    *show_hidden,
                    self.locale,
                );
                let title = if title.is_empty() {
                    match mode {
                        FileChooserMode::Open if model.options.directory => {
                            self.strings.select_folder_title.to_owned()
                        }
                        FileChooserMode::Open => self.strings.open_file_title.to_owned(),
                        FileChooserMode::Save => self.strings.save_file_title.to_owned(),
                    }
                } else {
                    title.clone()
                };
                let ui = FileChooserUi {
                    request_id: *id,
                    title: title.clone(),
                    model,
                    focus: FileFocus::List,
                    location_input_id: iced::widget::Id::unique(),
                    filename_input_id: iced::widget::Id::unique(),
                    scroll_id: iced::widget::Id::unique(),
                    viewport_height: 380.0,
                };
                self.windows
                    .insert(window, DialogWindow::File(Box::new(ui)));
                self.requests.insert(*id, window);
                // Start initial directory listing with a fresh generation.
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    let generation = ui.model.begin_navigation(initial_dir.clone());
                    self.spawn_listing(window, generation, initial_dir.clone());
                }
                title
            }
            OpenTaskKind::Access { id, spec } => {
                let model = AccessDialogModel::new(spec.clone(), self.locale);
                let title = model.title.clone();
                let ui = AccessUi {
                    request_id: *id,
                    title: title.clone(),
                    model,
                };
                self.windows
                    .insert(window, DialogWindow::Access(Box::new(ui)));
                self.requests.insert(*id, window);
                title
            }
        };
        let _ = title;
        let (width, height) = match &task.kind {
            OpenTaskKind::File { .. } => (860, 520),
            OpenTaskKind::Access { .. } => (560, 400),
        };
        self.open_window_task(window, width, height)
    }
}

enum OpenTaskKind {
    File {
        id: u64,
        mode: FileChooserMode,
        title: String,
        options: crate::file_chooser::FileChooserOptions,
        initial_dir: PathBuf,
        show_hidden: bool,
    },
    Access {
        id: u64,
        spec: crate::access::AccessDialogSpec,
    },
}

struct OpenTask {
    kind: OpenTaskKind,
}

impl From<FileChooserTask> for OpenTask {
    fn from(task: FileChooserTask) -> Self {
        Self {
            kind: OpenTaskKind::File {
                id: task.id,
                mode: task.mode,
                title: task.title,
                options: task.options,
                initial_dir: task.initial_dir,
                show_hidden: task.show_hidden,
            },
        }
    }
}

impl From<AccessTask> for OpenTask {
    fn from(task: AccessTask) -> Self {
        Self {
            kind: OpenTaskKind::Access {
                id: task.id,
                spec: task.spec,
            },
        }
    }
}

impl DialogApp {
    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::NewXdgWindow { .. } => Task::none(),
            Message::Command(command) => self.handle_command(command),
            Message::ListingDone(result) => self.handle_listing_done(result),
            Message::WindowClosed(window) => self.handle_window_closed(window),
            Message::CloseRequested(window) => self.handle_close_requested(window),
            Message::KeyPressed {
                window,
                key,
                modifiers,
            } => self.handle_key(window, key, modifiers),
            Message::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers;
                Task::none()
            }
            Message::FileNavigate { window, path } => self.begin_navigation(window, path),
            Message::FileNavigateUp { window } => {
                let parent = match self.windows.get_mut(&window) {
                    Some(DialogWindow::File(ui)) => ui.model.navigate_parent(),
                    _ => None,
                };
                match parent {
                    Some(path) => self.begin_navigation(window, path),
                    None => Task::none(),
                }
            }
            Message::FilePlace { window, path } => self.begin_navigation(window, path),
            Message::FileLocationEdited { window, text } => {
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    ui.model.location_text = text;
                    ui.model.location_error = None;
                }
                Task::none()
            }
            Message::FileLocationSubmitted { window } => {
                let path = match self.windows.get_mut(&window) {
                    Some(DialogWindow::File(ui)) => ui.model.submit_location().ok(),
                    _ => None,
                };
                match path {
                    Some(path) => self.begin_navigation(window, path),
                    None => Task::none(),
                }
            }
            Message::FileLocationToggle { window } => {
                let mut focus_task = None;
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    if ui.model.location_editing {
                        ui.model.location_editing = false;
                        ui.model.remember_current_location();
                        ui.model.location_error = None;
                        if ui.focus == FileFocus::Location {
                            ui.focus = FileFocus::List;
                        }
                    } else {
                        ui.model.location_editing = true;
                        ui.model.location_error = None;
                        ui.focus = FileFocus::Location;
                        focus_task = Some(operation::focus(ui.location_input_id.clone()));
                    }
                }
                focus_task.unwrap_or_else(Task::none)
            }
            Message::FileHiddenToggled {
                window,
                show_hidden,
            } => {
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    ui.model.set_hidden(show_hidden);
                }
                self.scroll_to_top(window)
            }
            Message::FileFilterSelected { window, index } => {
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    ui.model.set_filter_index(index);
                }
                self.scroll_to_top(window)
            }
            Message::FileRowClicked { window, index } => {
                let entry = match self.windows.get(&window) {
                    Some(DialogWindow::File(ui)) => ui
                        .model
                        .visible_entries()
                        .get(index)
                        .map(|entry| (*entry).clone()),
                    _ => None,
                };
                let Some(entry) = entry else {
                    return Task::none();
                };
                if entry.is_dir {
                    self.begin_navigation(window, entry.path)
                } else {
                    let ctrl = self.modifiers.control();
                    let shift = self.modifiers.shift();
                    if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                        ui.model.select_index(index, ctrl, shift);
                        ui.focus = FileFocus::List;
                    }
                    Task::none()
                }
            }
            Message::FileFilenameEdited { window, text } => {
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    ui.model.filename = text;
                    ui.model.error_message = None;
                }
                Task::none()
            }
            Message::FileChoiceSelected { window, id, value } => {
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    ui.model.set_choice(&id, value);
                }
                Task::none()
            }
            Message::FileScrolled {
                window,
                offset_y,
                viewport_height,
            } => {
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    ui.model.scroll_offset = offset_y.max(0.0);
                    ui.viewport_height = viewport_height.max(ROW_HEIGHT);
                }
                Task::none()
            }
            Message::FileConfirm { window } => self.confirm_file(window),
            Message::FileCancel { window } => {
                self.complete_window(window, DialogResult::cancelled())
            }
            Message::FileReplaceCancel { window } => {
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    ui.model.cancel_replace_confirmation();
                    ui.focus = FileFocus::Accept;
                }
                Task::none()
            }
            Message::FileReplaceConfirm { window } => self.confirm_replace_file(window),
            Message::AccessGrant { window } => self.access_decision(window, true),
            Message::AccessDeny { window } => self.access_decision(window, false),
            Message::AccessChoiceSelected { window, id, value } => {
                if let Some(DialogWindow::Access(ui)) = self.windows.get_mut(&window) {
                    ui.model.set_choice(&id, value);
                }
                Task::none()
            }
        }
    }

    fn handle_command(&mut self, command: DialogCommand) -> Task<Message> {
        match command {
            DialogCommand::FileChooser(task) => {
                if !self.coordinator.is_pending(task.id) {
                    return Task::none();
                }
                debug!(
                    request_id = task.id,
                    "dialog UI received file chooser request"
                );
                self.open_task(task)
            }
            DialogCommand::Access(task) => {
                if !self.coordinator.is_pending(task.id) {
                    return Task::none();
                }
                debug!(request_id = task.id, "dialog UI received access request");
                self.open_task(task)
            }
            DialogCommand::Cancel(id) => {
                if let Some(window) = self.requests.get(&id).copied() {
                    if let Some(state) = self.windows.remove(&window) {
                        let request_id = state.request_id();
                        self.requests.remove(&request_id);
                    }
                    iced::window::close(window)
                } else {
                    Task::none()
                }
            }
        }
    }

    fn handle_listing_done(&mut self, result: ListingResult) -> Task<Message> {
        let applied = match self.windows.get_mut(&result.window) {
            Some(DialogWindow::File(ui)) => {
                ui.model
                    .apply_listing(result.generation, result.path, result.result)
            }
            _ => false,
        };
        if applied {
            let _ = self.scroll_to_top(result.window);
        }
        Task::none()
    }

    fn handle_window_closed(&mut self, window: iced::window::Id) -> Task<Message> {
        if let Some(state) = self.windows.remove(&window) {
            let request_id = state.request_id();
            self.requests.remove(&request_id);
            self.coordinator
                .complete_request(request_id, DialogResult::cancelled());
        }
        Task::none()
    }

    fn handle_close_requested(&mut self, window: iced::window::Id) -> Task<Message> {
        if self.windows.contains_key(&window) {
            self.complete_window(window, DialogResult::cancelled())
        } else {
            Task::none()
        }
    }

    fn handle_key(
        &mut self,
        window: iced::window::Id,
        key: Key,
        modifiers: Modifiers,
    ) -> Task<Message> {
        let mut pending = PendingAction::None;
        let mut tasks: Vec<Task<Message>> = Vec::new();
        let mut navigate: Option<PathBuf> = None;
        let mut scroll_row: Option<usize> = None;
        let mut scroll_top = false;
        let Some(state) = self.windows.get_mut(&window) else {
            return Task::none();
        };
        match state {
            DialogWindow::File(ui) => {
                let editing_location = ui.model.location_editing && ui.focus == FileFocus::Location;
                let editing_text = editing_location || ui.focus == FileFocus::Filename;
                match &key {
                    Key::Named(Named::Escape) => {
                        if ui.model.replace_confirmation() {
                            pending = PendingAction::FileReplaceCancel;
                        } else {
                            pending = PendingAction::CancelDialog;
                        }
                    }
                    Key::Named(Named::Enter) => {
                        if ui.model.replace_confirmation() {
                            pending = if ui.focus == FileFocus::Cancel {
                                PendingAction::FileReplaceCancel
                            } else {
                                PendingAction::FileReplaceConfirm
                            };
                        } else if editing_location {
                            // text_input on_submit handles location submission.
                        } else if ui.focus == FileFocus::Cancel {
                            pending = PendingAction::CancelDialog;
                        } else if ui.focus == FileFocus::List
                            && !editing_text
                            && let Some(entry) = ui.model.cursor_entry()
                        {
                            if entry.is_dir {
                                navigate = Some(entry.path);
                            } else {
                                if ui.model.selected.is_empty()
                                    && let Some(index) = ui.model.cursor
                                {
                                    ui.model.select_index(index, false, false);
                                }
                                pending = PendingAction::FileConfirm;
                            }
                        } else if ui.focus != FileFocus::Location {
                            pending = PendingAction::FileConfirm;
                        }
                    }
                    Key::Named(Named::Tab) => {
                        tasks.extend(ui.cycle_focus(modifiers.shift()));
                    }
                    Key::Character(character) if modifiers.control() => {
                        match character.to_ascii_lowercase().as_str() {
                            "l" => {
                                ui.model.location_editing = true;
                                ui.model.location_error = None;
                                ui.focus = FileFocus::Location;
                                tasks.push(operation::focus(ui.location_input_id.clone()));
                            }
                            "h" => {
                                ui.model.toggle_hidden();
                                scroll_top = true;
                            }
                            "a" if !editing_text => {
                                ui.model.select_all();
                            }
                            _ => {}
                        }
                    }
                    Key::Named(Named::ArrowUp) if ui.focus == FileFocus::List && !editing_text => {
                        ui.model.move_cursor(-1);
                        scroll_row = ui.model.cursor;
                    }
                    Key::Named(Named::ArrowDown)
                        if ui.focus == FileFocus::List && !editing_text =>
                    {
                        ui.model.move_cursor(1);
                        scroll_row = ui.model.cursor;
                    }
                    Key::Named(Named::Home) if ui.focus == FileFocus::List && !editing_text => {
                        ui.model.cursor_home();
                        scroll_row = ui.model.cursor;
                    }
                    Key::Named(Named::End) if ui.focus == FileFocus::List && !editing_text => {
                        ui.model.cursor_end();
                        scroll_row = ui.model.cursor;
                    }
                    _ => {}
                }
            }
            DialogWindow::Access(ui) => match &key {
                Key::Named(Named::Escape) => pending = PendingAction::AccessDeny,
                Key::Named(Named::Tab) => ui.model.toggle_focus(modifiers.shift()),
                Key::Named(Named::Enter) | Key::Named(Named::Space) => {
                    pending = if ui.model.focus_grant {
                        PendingAction::AccessGrant
                    } else {
                        PendingAction::AccessDeny
                    };
                }
                _ => {}
            },
        }
        if let Some(path) = navigate {
            return self.begin_navigation(window, path);
        }
        if scroll_top {
            tasks.push(self.scroll_to_top(window));
        }
        if let Some(row) = scroll_row {
            tasks.push(self.scroll_to_row(window, row));
        }
        match pending {
            PendingAction::None => {}
            PendingAction::CancelDialog => {
                tasks.push(self.complete_window(window, DialogResult::cancelled()));
            }
            PendingAction::FileConfirm => tasks.push(self.confirm_file(window)),
            PendingAction::FileReplaceCancel => {
                if let Some(DialogWindow::File(ui)) = self.windows.get_mut(&window) {
                    ui.model.cancel_replace_confirmation();
                    ui.focus = FileFocus::Accept;
                }
            }
            PendingAction::FileReplaceConfirm => tasks.push(self.confirm_replace_file(window)),
            PendingAction::AccessDeny => tasks.push(self.access_decision(window, false)),
            PendingAction::AccessGrant => tasks.push(self.access_decision(window, true)),
        }
        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }

    fn view(&self, window: iced::window::Id) -> Element<'_, Message> {
        match self.windows.get(&window) {
            Some(DialogWindow::File(ui)) => self.view_file(window, ui),
            Some(DialogWindow::Access(ui)) => self.view_access(window, ui),
            None => empty_page(&self.tokens),
        }
    }

    fn view_file<'a>(
        &'a self,
        window: iced::window::Id,
        ui: &'a FileChooserUi,
    ) -> Element<'a, Message> {
        let tokens = &self.tokens;
        let strings = ui.model.strings;
        if let Some(target) = &ui.model.replace_target {
            let file_name = target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let replace_focused = ui.focus == FileFocus::Accept;
            let cancel_focused = ui.focus == FileFocus::Cancel;
            let tokens_cancel = tokens.clone();
            let cancel_button = button(text(strings.cancel).size(tokens.typography.font_size_body))
                .on_press(Message::FileReplaceCancel { window })
                .padding([tokens.spacing.medium, tokens.spacing.large])
                .style(move |_, status| {
                    secondary_button_style(&tokens_cancel, status, cancel_focused)
                });
            let tokens_replace = tokens.clone();
            let replace_button =
                button(text(strings.replace).size(tokens.typography.font_size_body))
                    .on_press(Message::FileReplaceConfirm { window })
                    .padding([tokens.spacing.medium, tokens.spacing.large])
                    .style(move |_, status| {
                        primary_button_style(&tokens_replace, status, replace_focused)
                    });
            let card_tokens = tokens.clone();
            let card = container(
                column![
                    text(strings.replace_title)
                        .size(tokens.typography.font_size_large)
                        .font(style::ui_font(tokens)),
                    text(strings.replace_message)
                        .size(tokens.typography.font_size_body)
                        .font(style::ui_font(tokens)),
                    text(file_name).size(tokens.typography.font_size_body),
                    row![cancel_button, replace_button]
                        .spacing(tokens.spacing.medium)
                        .align_y(Alignment::Center),
                ]
                .spacing(tokens.spacing.large)
                .width(Length::Fill),
            )
            .padding(tokens.spacing.xl)
            .width(Length::Fixed(420.0))
            .style(move |_| style::surface(&card_tokens));
            return container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .style({
                    let tokens = tokens.clone();
                    move |_| style::background(&tokens)
                })
                .into();
        }

        let model = &ui.model;
        let editing_focused = ui.focus == FileFocus::Location;
        let location_row: Element<'_, Message> = if model.location_editing {
            let tokens_input = tokens.clone();
            let input = text_input(strings.location_placeholder, &model.location_text)
                .id(ui.location_input_id.clone())
                .on_input(move |text| Message::FileLocationEdited { window, text })
                .on_submit(Message::FileLocationSubmitted { window })
                .padding(8)
                .style(move |_, status| style::text_input(&tokens_input, status));
            let tokens_cancel = tokens.clone();
            let edit_button =
                button(text(strings.location).size(tokens.typography.font_size_small))
                    .on_press(Message::FileLocationToggle { window })
                    .padding([4, 8])
                    .style(move |_, status| {
                        secondary_button_style(&tokens_cancel, status, editing_focused)
                    });
            row![input, edit_button]
                .spacing(tokens.spacing.small)
                .align_y(Alignment::Center)
                .into()
        } else {
            let mut breadcrumb: Vec<Element<'_, Message>> = Vec::new();
            for (label, path) in breadcrumb_paths(&model.current_dir) {
                let tokens_btn = tokens.clone();
                breadcrumb.push(
                    button(text(label).size(tokens.typography.font_size_body))
                        .on_press(Message::FilePlace {
                            window,
                            path: path.clone(),
                        })
                        .padding([4, 8])
                        .style(move |_, status| row_button_style(&tokens_btn, status, false, false))
                        .into(),
                );
            }
            if let Some(error) = &model.location_error {
                breadcrumb.push(
                    text(error.clone())
                        .size(tokens.typography.font_size_small)
                        .style({
                            let color = tokens.colors.error;
                            move |_| style::colored_text_style(color)
                        })
                        .into(),
                );
            }
            let tokens_edit = tokens.clone();
            let edit_button =
                button(text(strings.location).size(tokens.typography.font_size_small))
                    .on_press(Message::FileLocationToggle { window })
                    .padding([4, 8])
                    .style(move |_, status| secondary_button_style(&tokens_edit, status, false));
            let row_items = row(breadcrumb).spacing(2).align_y(Alignment::Center);
            row![row_items, Space::new().width(Length::Fill), edit_button]
                .spacing(tokens.spacing.small)
                .align_y(Alignment::Center)
                .into()
        };

        let up_button = button(text("\u{2191}").size(tokens.typography.font_size_body))
            .on_press_maybe(
                model
                    .navigate_parent()
                    .map(|_| Message::FileNavigateUp { window }),
            )
            .padding([4, 10])
            .style({
                let tokens = tokens.clone();
                move |_, status| secondary_button_style(&tokens, status, false)
            });
        let home_path = self
            .places
            .iter()
            .find(|place| place.kind == PlaceKind::Home)
            .map(|place| place.path.clone());
        let home_button = button(text(strings.home).size(tokens.typography.font_size_small))
            .on_press_maybe(home_path.map(|path| Message::FileNavigate { window, path }))
            .padding([4, 10])
            .style({
                let tokens = tokens.clone();
                move |_, status| secondary_button_style(&tokens, status, false)
            });
        let hidden_checkbox = checkbox(model.show_hidden)
            .label(strings.show_hidden)
            .on_toggle(move |show_hidden| Message::FileHiddenToggled {
                window,
                show_hidden,
            })
            .size(16)
            .text_size(tokens.typography.font_size_small);

        let filter_labels = model.filter_labels();
        let filter_choices: Vec<FilterChoice> = filter_labels
            .iter()
            .enumerate()
            .map(|(index, label)| FilterChoice {
                index,
                label: label.clone(),
            })
            .collect();
        let selected_filter = filter_choices
            .iter()
            .find(|choice| choice.index == model.filter_index)
            .cloned();
        let tokens_pick = tokens.clone();
        let filter_picker: Element<'_, Message> = if model.options.filters.is_empty() {
            text(model.selected_filter_label())
                .size(tokens.typography.font_size_small)
                .into()
        } else {
            pick_list_widget(
                filter_choices,
                selected_filter,
                move |choice: FilterChoice| Message::FileFilterSelected {
                    window,
                    index: choice.index,
                },
            )
            .width(Length::Fixed(220.0))
            .text_size(tokens.typography.font_size_small)
            .style(move |_theme, _status| pick_list_style(&tokens_pick))
            .into()
        };

        let toolbar = row![
            up_button,
            home_button,
            hidden_checkbox,
            Space::new().width(Length::Fill),
            filter_picker
        ]
        .spacing(tokens.spacing.medium)
        .align_y(Alignment::Center);

        let mut sidebar_items: Vec<Element<'_, Message>> = Vec::new();
        for place in &self.places {
            let selected = place.path == model.current_dir;
            let label = place.kind.label(&strings);
            let tokens_btn = tokens.clone();
            let icon = icons::icon_from(tokens, |icons| &icons.files)
                .width(16)
                .height(16);
            sidebar_items.push(
                button(
                    row![icon, text(label).size(tokens.typography.font_size_body)]
                        .spacing(tokens.spacing.medium)
                        .align_y(Alignment::Center),
                )
                .on_press(Message::FilePlace {
                    window,
                    path: place.path.clone(),
                })
                .padding([6, 8])
                .width(Length::Fill)
                .style(move |_, status| row_button_style(&tokens_btn, status, selected, false))
                .into(),
            );
        }
        let sidebar = container(
            scrollable(column(sidebar_items).spacing(2))
                .height(Length::Fill)
                .width(Length::Fill),
        )
        .width(Length::Fixed(176.0))
        .height(Length::Fill)
        .padding(tokens.spacing.small)
        .style({
            let tokens = tokens.clone();
            move |_| style::surface(&tokens)
        });

        let list_header = row![
            text(strings.name_column)
                .size(tokens.typography.font_size_small)
                .width(Length::Fill),
            text(strings.size_column)
                .size(tokens.typography.font_size_small)
                .width(Length::Fixed(92.0)),
            text(strings.modified_column)
                .size(tokens.typography.font_size_small)
                .width(Length::Fixed(146.0)),
        ]
        .spacing(tokens.spacing.small)
        .padding([0, 6]);

        let list_body: Element<'_, Message> = if model.loading {
            container(
                text(strings.loading)
                    .size(tokens.typography.font_size_body)
                    .style({
                        let tokens = tokens.clone();
                        move |_| style::muted_text_style(&tokens)
                    }),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into()
        } else if let Some(error) = &model.error_message {
            container(
                text(error.clone())
                    .size(tokens.typography.font_size_body)
                    .style({
                        let color = tokens.colors.error;
                        move |_| style::colored_text_style(color)
                    }),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .padding(tokens.spacing.large)
            .into()
        } else {
            let visible = model.visible_entries();
            if visible.is_empty() {
                container(
                    text(strings.empty_directory)
                        .size(tokens.typography.font_size_body)
                        .style({
                            let tokens = tokens.clone();
                            move |_| style::muted_text_style(&tokens)
                        }),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .into()
            } else {
                let viewport_rows =
                    (ui.viewport_height / ROW_HEIGHT).ceil() as usize + LIST_OVERSCAN * 2;
                let start = ((model.scroll_offset / ROW_HEIGHT).floor() as usize)
                    .saturating_sub(LIST_OVERSCAN)
                    .min(visible.len());
                let end = (start + viewport_rows.max(1)).min(visible.len());
                let mut entries: Vec<Element<'_, Message>> = Vec::new();
                if start > 0 {
                    entries.push(
                        container(Space::new())
                            .height(Length::Fixed(start as f32 * ROW_HEIGHT))
                            .into(),
                    );
                }
                for (offset, entry) in visible[start..end].iter().enumerate() {
                    let index = start + offset;
                    let selected = model.selected.contains(&entry.path);
                    let cursor = model.cursor == Some(index);
                    let tokens_btn = tokens.clone();
                    let icon = if entry.is_dir {
                        icons::icon_from(tokens, |icons| &icons.files)
                            .width(18)
                            .height(18)
                    } else {
                        icons::icon_from(tokens, |icons| &icons.launcher)
                            .width(18)
                            .height(18)
                    };
                    let size_text = if entry.is_dir {
                        String::new()
                    } else {
                        format_size(entry.size, model.locale)
                    };
                    let modified_text = entry
                        .modified
                        .map(|modified| format_modified(modified, model.locale))
                        .unwrap_or_else(|| "-".to_owned());
                    entries.push(
                        button(
                            row![
                                icon,
                                text(entry.name.clone())
                                    .size(tokens.typography.font_size_body)
                                    .width(Length::Fill),
                                text(size_text)
                                    .size(tokens.typography.font_size_small)
                                    .width(Length::Fixed(92.0)),
                                text(modified_text)
                                    .size(tokens.typography.font_size_small)
                                    .width(Length::Fixed(146.0)),
                            ]
                            .spacing(tokens.spacing.small)
                            .align_y(Alignment::Center),
                        )
                        .on_press(Message::FileRowClicked { window, index })
                        .padding([4, 6])
                        .width(Length::Fill)
                        .height(Length::Fixed(ROW_HEIGHT))
                        .style(move |_, status| {
                            row_button_style(&tokens_btn, status, selected, cursor)
                        })
                        .into(),
                    );
                }
                if end < visible.len() {
                    entries.push(
                        container(Space::new())
                            .height(Length::Fixed((visible.len() - end) as f32 * ROW_HEIGHT))
                            .into(),
                    );
                }
                let scroll_content = column(entries).spacing(0).width(Length::Fill);
                scrollable(scroll_content)
                    .id(ui.scroll_id.clone())
                    .height(Length::Fill)
                    .width(Length::Fill)
                    .on_scroll(move |viewport| Message::FileScrolled {
                        window,
                        offset_y: viewport.absolute_offset().y,
                        viewport_height: viewport.bounds().height,
                    })
                    .into()
            }
        };

        let list_panel = container(column![list_header, list_body].spacing(tokens.spacing.small))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(tokens.spacing.small)
            .style({
                let tokens = tokens.clone();
                move |_| style::surface(&tokens)
            });

        let main_area = row![sidebar, list_panel]
            .spacing(tokens.spacing.medium)
            .height(Length::Fill);

        let mut bottom_controls: Vec<Element<'_, Message>> = Vec::new();
        if model.mode == FileChooserMode::Save {
            let label = text(strings.filename)
                .size(tokens.typography.font_size_small)
                .width(Length::Fixed(90.0));
            let tokens_input = tokens.clone();
            let input = text_input(strings.filename_placeholder, &model.filename)
                .id(ui.filename_input_id.clone())
                .on_input(move |text| Message::FileFilenameEdited { window, text })
                .on_submit(Message::FileConfirm { window })
                .padding(8)
                .width(Length::Fill)
                .style(move |_, status| style::text_input(&tokens_input, status));
            bottom_controls.push(
                row![label, input]
                    .spacing(tokens.spacing.small)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .into(),
            );
        }
        for (index, group) in model.choices.iter().enumerate() {
            bottom_controls.push(choice_widget_row(
                window,
                group,
                model.selected_choices.get(&group.id).map(String::as_str),
                tokens,
                &strings,
                true,
                index,
            ));
        }
        for error in model
            .location_error
            .iter()
            .chain(model.error_message.iter())
        {
            bottom_controls.push(
                text(error.clone())
                    .size(tokens.typography.font_size_small)
                    .style({
                        let color = tokens.colors.error;
                        move |_| style::colored_text_style(color)
                    })
                    .into(),
            );
        }

        let summary = if model.mode == FileChooserMode::Open {
            model.selected_summary()
        } else {
            String::new()
        };
        let accept_focused = ui.focus == FileFocus::Accept;
        let cancel_focused = ui.focus == FileFocus::Cancel;
        let tokens_cancel = tokens.clone();
        let cancel_button = button(text(strings.cancel).size(tokens.typography.font_size_body))
            .on_press(Message::FileCancel { window })
            .padding([tokens.spacing.medium, tokens.spacing.large])
            .style(move |_, status| secondary_button_style(&tokens_cancel, status, cancel_focused));
        let accept_label = model.options.accept_label.clone().unwrap_or_else(|| {
            match model.mode {
                FileChooserMode::Open if model.options.directory => strings.select_action,
                FileChooserMode::Open => strings.open_action,
                FileChooserMode::Save => strings.save_action,
            }
            .to_owned()
        });
        let accept_enabled = match model.mode {
            FileChooserMode::Open => model.options.directory || !model.selected.is_empty(),
            FileChooserMode::Save => !model.filename.is_empty(),
        };
        let tokens_accept = tokens.clone();
        let accept_button = button(text(accept_label).size(tokens.typography.font_size_body))
            .on_press_maybe(accept_enabled.then_some(Message::FileConfirm { window }))
            .padding([tokens.spacing.medium, tokens.spacing.large])
            .style(move |_, status| primary_button_style(&tokens_accept, status, accept_focused));
        let actions = row![
            text(summary)
                .size(tokens.typography.font_size_small)
                .style({
                    let tokens = tokens.clone();
                    move |_| style::muted_text_style(&tokens)
                }),
            Space::new().width(Length::Fill),
            cancel_button,
            accept_button,
        ]
        .spacing(tokens.spacing.medium)
        .align_y(Alignment::Center);

        bottom_controls.push(actions.into());

        let mut content = column![location_row, toolbar, main_area]
            .spacing(tokens.spacing.medium)
            .height(Length::Fill);
        content = content.push(column(bottom_controls).spacing(tokens.spacing.small));

        let page_style_tokens = tokens.clone();
        container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(tokens.spacing.large)
            .style(move |_| style::background(&page_style_tokens))
            .into()
    }

    fn view_access<'a>(
        &'a self,
        window: iced::window::Id,
        ui: &'a AccessUi,
    ) -> Element<'a, Message> {
        let tokens = &self.tokens;
        let model = &ui.model;
        let strings = &model.strings;
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        let title_row: Element<'_, Message> = if model.icon.is_some() {
            row![
                icons::icon_from(tokens, |icons| &icons.settings)
                    .width(22)
                    .height(22),
                text(model.title.clone())
                    .size(tokens.typography.font_size_large)
                    .font(style::ui_font(tokens)),
            ]
            .spacing(tokens.spacing.medium)
            .align_y(Alignment::Center)
            .into()
        } else {
            text(model.title.clone())
                .size(tokens.typography.font_size_large)
                .font(style::ui_font(tokens))
                .into()
        };
        content.push(title_row);
        if !model.subtitle.is_empty() {
            content.push(
                text(model.subtitle.clone())
                    .size(tokens.typography.font_size_body)
                    .style({
                        let tokens = tokens.clone();
                        move |_| style::muted_text_style(&tokens)
                    })
                    .into(),
            );
        }
        if !model.body.is_empty() {
            let body_text = text(model.body.clone())
                .size(tokens.typography.font_size_body)
                .font(style::ui_font(tokens));
            content.push(
                container(scrollable(body_text).height(Length::Fixed(190.0)))
                    .width(Length::Fill)
                    .padding(tokens.spacing.small)
                    .style({
                        let tokens = tokens.clone();
                        move |_| style::surface(&tokens)
                    })
                    .into(),
            );
        }
        for (index, group) in model.choices.iter().enumerate() {
            content.push(choice_widget_row(
                window,
                group,
                model.selected_choices.get(&group.id).map(String::as_str),
                tokens,
                strings,
                false,
                index,
            ));
        }
        let tokens_deny = tokens.clone();
        let deny_label = model.deny_label.clone();
        let deny_button = button(text(deny_label).size(tokens.typography.font_size_body))
            .on_press(Message::AccessDeny { window })
            .padding([tokens.spacing.medium, tokens.spacing.large])
            .style(move |_, status| {
                secondary_button_style(&tokens_deny, status, !model.focus_grant)
            });
        let tokens_grant = tokens.clone();
        let grant_label = model.grant_label.clone();
        let grant_button = button(text(grant_label).size(tokens.typography.font_size_body))
            .on_press(Message::AccessGrant { window })
            .padding([tokens.spacing.medium, tokens.spacing.large])
            .style(move |_, status| primary_button_style(&tokens_grant, status, model.focus_grant));
        content.push(
            row![Space::new().width(Length::Fill), deny_button, grant_button]
                .spacing(tokens.spacing.medium)
                .align_y(Alignment::Center)
                .into(),
        );
        let card_tokens = tokens.clone();
        let card = container(
            column(content)
                .spacing(tokens.spacing.medium)
                .width(Length::Fill),
        )
        .padding(tokens.spacing.xl)
        .width(Length::Fixed(500.0))
        .style(move |_| style::surface(&card_tokens));
        container(card)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .padding(tokens.spacing.large)
            .style({
                let tokens = tokens.clone();
                move |_| style::background(&tokens)
            })
            .into()
    }
}

fn choice_widget_row<'a>(
    window: iced::window::Id,
    group: &ChoiceGroup,
    selected_id: Option<&str>,
    tokens: &FoxyTheme,
    strings: &DialogStrings,
    file_dialog: bool,
    _index: usize,
) -> Element<'a, Message> {
    let display = group.display_options(strings);
    let options: Vec<ChoiceItem> = display
        .iter()
        .map(|(id, label)| ChoiceItem {
            id: id.clone(),
            label: label.clone(),
        })
        .collect();
    let selected = selected_id
        .and_then(|selected_id| options.iter().find(|item| item.id == selected_id).cloned())
        .or_else(|| {
            options
                .iter()
                .find(|item| item.id == group.initial)
                .cloned()
        });
    let window_copy = window;
    let group_id = group.id.clone();
    let tokens_pick = tokens.clone();
    let picker = pick_list_widget(options, selected, move |item: ChoiceItem| {
        let value = item.id.clone();
        if file_dialog {
            Message::FileChoiceSelected {
                window: window_copy,
                id: group_id.clone(),
                value,
            }
        } else {
            Message::AccessChoiceSelected {
                window: window_copy,
                id: group_id.clone(),
                value,
            }
        }
    })
    .width(Length::Fill)
    .text_size(tokens.typography.font_size_small)
    .style(move |_theme, _status| pick_list_style(&tokens_pick));
    container(
        row![
            text(group.label.clone())
                .size(tokens.typography.font_size_small)
                .width(Length::Fixed(160.0)),
            picker,
        ]
        .spacing(tokens.spacing.small)
        .align_y(Alignment::Center)
        .width(Length::Fill),
    )
    .width(Length::Fill)
    .into()
}

fn empty_page(tokens: &FoxyTheme) -> Element<'_, Message> {
    let tokens = tokens.clone();
    container(Space::new())
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| style::background(&tokens))
        .into()
}

fn primary_button_style(
    tokens: &FoxyTheme,
    status: iced::widget::button::Status,
    focused: bool,
) -> iced::widget::button::Style {
    let mut base = style::primary_button(tokens, status);
    if focused {
        base.border = Border {
            color: style::to_iced_color(tokens.colors.focus_ring),
            width: 2.0,
            radius: tokens.radii.small.into(),
        };
    }
    base
}

fn secondary_button_style(
    tokens: &FoxyTheme,
    status: iced::widget::button::Status,
    focused: bool,
) -> iced::widget::button::Style {
    let mut base = style::secondary_button(tokens, status);
    if focused {
        base.border = Border {
            color: style::to_iced_color(tokens.colors.focus_ring),
            width: 2.0,
            radius: tokens.radii.small.into(),
        };
    }
    base
}

fn row_button_style(
    tokens: &FoxyTheme,
    status: iced::widget::button::Status,
    selected: bool,
    cursor: bool,
) -> iced::widget::button::Style {
    let hovered = matches!(
        status,
        iced::widget::button::Status::Hovered | iced::widget::button::Status::Pressed
    );
    let background = if selected {
        Some(Background::Color(style::to_iced_color(style::mix(
            tokens.colors.surface,
            tokens.colors.secondary,
            0.28,
        ))))
    } else if hovered {
        Some(Background::Color(style::to_iced_color(style::mix(
            tokens.colors.surface,
            tokens.colors.text,
            0.08,
        ))))
    } else {
        None
    };
    let border = if cursor {
        Border {
            color: style::to_iced_color(tokens.colors.focus_ring),
            width: 1.0,
            radius: tokens.radii.small.into(),
        }
    } else {
        Border::default()
    };
    iced::widget::button::Style {
        background,
        text_color: style::to_iced_color(tokens.colors.text),
        border,
        shadow: Default::default(),
        snap: false,
    }
}

fn pick_list_style(tokens: &FoxyTheme) -> iced::widget::pick_list::Style {
    iced::widget::pick_list::Style {
        text_color: style::to_iced_color(tokens.colors.text),
        placeholder_color: style::to_iced_color(tokens.colors.text_muted),
        handle_color: style::to_iced_color(tokens.colors.text_muted),
        background: Background::Color(style::to_iced_color(tokens.colors.background)),
        border: Border {
            color: style::to_iced_color(style::mix(
                tokens.colors.background,
                tokens.colors.border,
                0.26,
            )),
            width: 1.0,
            radius: tokens.radii.small.into(),
        },
    }
}

fn breadcrumb_paths(path: &Path) -> Vec<(String, PathBuf)> {
    let mut result = vec![("/".to_owned(), PathBuf::from("/"))];
    let mut accumulated = PathBuf::from("/");
    for component in path.components() {
        if let std::path::Component::Normal(part) = component {
            accumulated.push(part);
            result.push((part.to_string_lossy().into_owned(), accumulated.clone()));
        }
    }
    result
}

fn format_size(bytes: u64, _locale: Locale) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_modified(modified: SystemTime, locale: Locale) -> String {
    let seconds = modified
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::localtime_r(&seconds, &mut tm) };
    if result.is_null() {
        return "-".to_owned();
    }
    match locale {
        Locale::En => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        ),
        Locale::Ja => format!(
            "{:04}/{:02}/{:02} {:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        ),
    }
}

/// Runs the iced dialog daemon on the current thread.
pub fn run_dialogs(
    coordinator: Arc<DialogCoordinator>,
    command_receiver: UnboundedReceiver<DialogCommand>,
) -> Result<(), String> {
    let (shell_broadcast, _shell_events) = channel();
    let (listing_tx, listing_rx) = iced::futures::channel::mpsc::unbounded();
    let command_slot = CommandSlot(Arc::new(Mutex::new(Some(command_receiver))));
    let listing_slot = ListingSlot(Arc::new(Mutex::new(Some(listing_rx))));
    let tokens = FoxyTheme::default();
    let iced_theme = style::iced_theme(&tokens);
    let locale = current_locale();
    let strings = DialogStrings::for_locale(locale);
    let places = resolve_places(|key| std::env::var_os(key));

    let boot = move || {
        let state = DialogApp {
            coordinator: Arc::clone(&coordinator),
            tokens: tokens.clone(),
            iced_theme: iced_theme.clone(),
            locale,
            strings,
            windows: HashMap::new(),
            requests: HashMap::new(),
            listing_tx: listing_tx.clone(),
            command_slot: command_slot.clone(),
            listing_slot: listing_slot.clone(),
            modifiers: Modifiers::default(),
            places: places.clone(),
        };
        (state, Task::none())
    };

    debug!("starting dialog UI runtime");
    daemon(boot, "foxycat-portal", DialogApp::update, DialogApp::view)
        .title(|state: &DialogApp, window| state.window_title(window))
        .theme(|state: &DialogApp, _: iced::window::Id| state.iced_theme.clone())
        .style(|state: &DialogApp, _: &Theme| iced::theme::Style {
            background_color: style::to_iced_color(state.tokens.colors.background),
            text_color: style::to_iced_color(state.tokens.colors.text),
        })
        .subscription(DialogApp::subscription)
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
