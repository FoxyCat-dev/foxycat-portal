//! D-Bus FileChooser and Access backend interfaces
//! (`SPEC-PORTAL-001` FR-PORTAL-003/004/009/012).
//!
//! Each call registers an `org.freedesktop.impl.portal.Request` object,
//! forwards the parsed request to the iced dialog UI thread, and resolves
//! asynchronously with the standard portal response tuple.

use std::collections::HashMap;
use std::sync::Arc;

use futures::channel::oneshot;
use tracing::warn;
use zbus::interface;
use zbus::object_server::ObjectServer;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use crate::access::{
    AccessDialogSpec, MAX_ACCESS_BODY_BYTES, MAX_ACCESS_TITLE_BYTES, parse_access_options,
};
use crate::dialog_service::{AccessTask, DialogCoordinator, DialogResult, FileChooserTask};
use crate::file_chooser::{
    FileChooserMode, home_directory, parse_file_chooser_options, resolve_initial_directory,
};
use crate::portal::{validate_client_fields, validate_request_handle};

const MAX_TITLE_BYTES: usize = 8192;

pub struct DialogRequestInterface {
    coordinator: Arc<DialogCoordinator>,
    id: u64,
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl DialogRequestInterface {
    async fn close(&self) {
        self.coordinator.cancel_request(self.id);
    }
}

async fn register_and_wait(
    coordinator: &Arc<DialogCoordinator>,
    handle: &OwnedObjectPath,
    server: &ObjectServer,
    id: u64,
    rx: oneshot::Receiver<DialogResult>,
    launch: Result<(), String>,
) -> (u32, HashMap<String, OwnedValue>) {
    if let Err(message) = launch {
        coordinator.discard_request(id);
        let _ = server
            .remove::<DialogRequestInterface, _>(handle.as_str())
            .await;
        warn!(diagnostic = %message, "portal dialog unavailable");
        return (2, HashMap::new());
    }
    let result = match rx.await {
        Ok(result) => result,
        Err(_) => DialogResult::error(),
    };
    let _ = server
        .remove::<DialogRequestInterface, _>(handle.as_str())
        .await;
    (result.response, result.results)
}

#[derive(Clone)]
pub struct FileChooserPortal {
    pub coordinator: Arc<DialogCoordinator>,
}

impl FileChooserPortal {
    #[allow(clippy::too_many_arguments)]
    async fn handle_chooser(
        &self,
        mode: FileChooserMode,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
        server: &ObjectServer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        if let Err(message) = validate_request_handle(&handle) {
            warn!(diagnostic = %message, "FileChooser request rejected");
            return (2, HashMap::new());
        }
        if let Err(message) = validate_client_fields(&app_id, &parent_window) {
            warn!(diagnostic = %message, "FileChooser request rejected");
            return (2, HashMap::new());
        }
        if title.len() > MAX_TITLE_BYTES {
            warn!("FileChooser request rejected: title is too long");
            return (2, HashMap::new());
        }
        let parsed = match parse_file_chooser_options(mode, &options) {
            Ok(parsed) => parsed,
            Err(message) => {
                warn!(diagnostic = %message, "FileChooser request rejected");
                return (2, HashMap::new());
            }
        };
        let loaded_state = self.coordinator.state_store().load();
        let home = home_directory();
        let initial_dir = resolve_initial_directory(
            &parsed,
            loaded_state.last_file_chooser_dir.as_deref(),
            home.as_deref(),
        );
        let show_hidden = self.coordinator.config().file_chooser.show_hidden;

        let (id, rx) = self.coordinator.create_request();
        let request_interface = DialogRequestInterface {
            coordinator: Arc::clone(&self.coordinator),
            id,
        };
        match server.at(handle.as_str(), request_interface).await {
            Ok(true) => {}
            Ok(false) => {
                self.coordinator.discard_request(id);
                warn!("FileChooser Request handle path is already registered");
                return (2, HashMap::new());
            }
            Err(error) => {
                self.coordinator.discard_request(id);
                warn!(%error, "failed to export FileChooser Request object");
                return (2, HashMap::new());
            }
        }
        let task = FileChooserTask {
            id,
            mode,
            title,
            options: parsed,
            initial_dir,
            show_hidden,
        };
        let launch = self.coordinator.open_file_chooser(task);
        register_and_wait(&self.coordinator, &handle, server, id, rx, launch).await
    }
}

#[interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooserPortal {
    #[zbus(out_args("response", "results"))]
    #[allow(clippy::too_many_arguments)]
    async fn open_file(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        self.handle_chooser(
            FileChooserMode::Open,
            handle,
            app_id,
            parent_window,
            title,
            options,
            server,
        )
        .await
    }

    #[zbus(out_args("response", "results"))]
    #[allow(clippy::too_many_arguments)]
    async fn save_file(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        self.handle_chooser(
            FileChooserMode::Save,
            handle,
            app_id,
            parent_window,
            title,
            options,
            server,
        )
        .await
    }
}

#[derive(Clone)]
pub struct AccessPortal {
    pub coordinator: Arc<DialogCoordinator>,
}

#[interface(name = "org.freedesktop.impl.portal.Access")]
impl AccessPortal {
    #[zbus(out_args("response", "results"))]
    #[allow(clippy::too_many_arguments)]
    async fn access_dialog(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        subtitle: String,
        body: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        if let Err(message) = validate_request_handle(&handle) {
            warn!(diagnostic = %message, "Access request rejected");
            return (2, HashMap::new());
        }
        if let Err(message) = validate_client_fields(&app_id, &parent_window) {
            warn!(diagnostic = %message, "Access request rejected");
            return (2, HashMap::new());
        }
        if title.len() > MAX_ACCESS_TITLE_BYTES || subtitle.len() > MAX_ACCESS_TITLE_BYTES {
            warn!("Access request rejected: title or subtitle is too long");
            return (2, HashMap::new());
        }
        if body.len() > MAX_ACCESS_BODY_BYTES {
            warn!("Access request rejected: body is too long");
            return (2, HashMap::new());
        }
        let parsed = match parse_access_options(&options) {
            Ok(parsed) => parsed,
            Err(message) => {
                warn!(diagnostic = %message, "Access request rejected");
                return (2, HashMap::new());
            }
        };
        let (id, rx) = self.coordinator.create_request();
        let request_interface = DialogRequestInterface {
            coordinator: Arc::clone(&self.coordinator),
            id,
        };
        match server.at(handle.as_str(), request_interface).await {
            Ok(true) => {}
            Ok(false) => {
                self.coordinator.discard_request(id);
                warn!("Access Request handle path is already registered");
                return (2, HashMap::new());
            }
            Err(error) => {
                self.coordinator.discard_request(id);
                warn!(%error, "failed to export Access Request object");
                return (2, HashMap::new());
            }
        }
        let task = AccessTask {
            id,
            spec: AccessDialogSpec {
                title,
                subtitle,
                body,
                options: parsed,
            },
        };
        let launch = self.coordinator.open_access(task);
        register_and_wait(&self.coordinator, &handle, server, id, rx, launch).await
    }
}
