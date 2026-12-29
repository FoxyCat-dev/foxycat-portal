//! D-Bus portal backend service (`SPEC-PORTAL-001` FR-PORTAL-001/002/007/008/013/015).
//!
//! Owns `org.freedesktop.impl.portal.desktop.foxycat` and serves the
//! FileChooser, Access, Screenshot, Settings, OpenURI, Notification and
//! minimal AppChooser compatibility backend interfaces at
//! `/org/freedesktop/portal/desktop`. Interactive requests
//! register a Request object at the frontend-provided handle path and complete
//! asynchronously.

use std::collections::HashMap;
use std::sync::Arc;

use foxycat_ui::dnd::file_uri_from_path;
use tracing::{error, info, warn};
use zbus::connection::Builder;
use zbus::object_server::ObjectServer;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, interface};

use crate::app_chooser::AppChooserPortal;
use crate::dialog_portal::{AccessPortal, FileChooserPortal};
use crate::dialog_service::DialogCoordinator;
use crate::notification::NotificationPortal;
use crate::open_uri::OpenUriPortal;
use crate::portal_ui::PortalUiRuntime;
use crate::service::{Outcome, ServiceShared};
use crate::settings::SettingsPortal;
use crate::state::StateStore;

pub const SERVICE_NAME: &str = "org.freedesktop.impl.portal.desktop.foxycat";
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
pub const REQUEST_PREFIX: &str = "/org/freedesktop/portal/desktop/request/";
pub const AVAILABLE_TARGETS: u32 = 1 | 4; // Screen | Area
pub const INTERFACE_VERSION: u32 = 3;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScreenshotOptions {
    pub handle_token: Option<String>,
    pub modal: bool,
    pub interactive: bool,
    pub target: Option<u32>,
    pub permission_store_checked: bool,
}

pub(crate) fn option_string(value: &OwnedValue) -> Result<String, String> {
    <&str>::try_from(value)
        .map(str::to_owned)
        .map_err(|_| "option value is not a string".to_owned())
}

/// Validates and parses the Screenshot options vardict. Types must match the
/// portal spec and unknown keys are rejected as malformed options.
pub fn parse_screenshot_options(
    options: &HashMap<String, OwnedValue>,
) -> Result<ScreenshotOptions, String> {
    let mut parsed = ScreenshotOptions::default();
    for (key, value) in options {
        match key.as_str() {
            "handle_token" => {
                let token = option_string(value)?;
                validate_handle_token(&token)?;
                parsed.handle_token = Some(token);
            }
            "modal" => {
                parsed.modal =
                    bool::try_from(value).map_err(|_| "modal must be a boolean".to_owned())?;
            }
            "interactive" => {
                parsed.interactive = bool::try_from(value)
                    .map_err(|_| "interactive must be a boolean".to_owned())?;
            }
            "target" => {
                let target = u32::try_from(value)
                    .map_err(|_| "target must be an unsigned integer".to_owned())?;
                if target != 1 && target != 4 {
                    return Err(format!(
                        "unsupported screenshot target {target}; available targets are Screen and Area"
                    ));
                }
                parsed.target = Some(target);
            }
            "permission_store_checked" => {
                parsed.permission_store_checked = bool::try_from(value)
                    .map_err(|_| "permission_store_checked must be a boolean".to_owned())?;
            }
            other => {
                return Err(format!("unknown Screenshot option {other:?}"));
            }
        }
    }
    Ok(parsed)
}

/// Validates a D-Bus object path element used for `handle_token`.
pub(crate) fn validate_handle_token(token: &str) -> Result<(), String> {
    if token.is_empty() || token.len() > 255 {
        return Err("handle_token must be a non-empty object path element".to_owned());
    }
    if !token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err("handle_token must contain only ASCII letters, digits or '_'".to_owned());
    }
    Ok(())
}

pub(crate) fn validate_request_handle(handle: &OwnedObjectPath) -> Result<(), String> {
    let path = handle.as_str();
    if !path.starts_with(REQUEST_PREFIX) || path.len() >= 1024 {
        return Err("invalid Request handle object path".to_owned());
    }
    if path.len() == REQUEST_PREFIX.len() {
        return Err("invalid Request handle object path".to_owned());
    }
    Ok(())
}

pub(crate) fn validate_client_fields(app_id: &str, parent_window: &str) -> Result<(), String> {
    if app_id.len() > 8192 || parent_window.len() > 8192 {
        return Err("portal request strings are too long".to_owned());
    }
    Ok(())
}

fn empty_results() -> HashMap<String, OwnedValue> {
    HashMap::new()
}

fn portal_error() -> (u32, HashMap<String, OwnedValue>) {
    (2, empty_results())
}

fn portal_cancelled() -> (u32, HashMap<String, OwnedValue>) {
    (1, empty_results())
}

fn response_for_outcome(outcome: Outcome) -> (u32, HashMap<String, OwnedValue>) {
    match outcome {
        Outcome::Success(path) => match file_uri_from_path(&path) {
            Ok(uri) => {
                let mut results = HashMap::new();
                match OwnedValue::try_from(Value::from(uri)) {
                    Ok(value) => {
                        results.insert("uri".to_owned(), value);
                        (0, results)
                    }
                    Err(error) => {
                        error!(%error, "failed to encode screenshot URI result");
                        portal_error()
                    }
                }
            }
            Err(error) => {
                error!(%error, "failed to encode screenshot file URI");
                portal_error()
            }
        },
        Outcome::Cancelled => portal_cancelled(),
        Outcome::Error(message) => {
            warn!(diagnostic = %message, "Screenshot request failed");
            portal_error()
        }
    }
}

pub struct RequestInterface {
    shared: Arc<ServiceShared>,
    id: u64,
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestInterface {
    async fn close(&self) {
        self.shared.cancel_request(self.id);
    }
}

pub struct ScreenshotPortal {
    shared: Arc<ServiceShared>,
}

#[interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl ScreenshotPortal {
    /// Handles a Screenshot portal backend request.
    #[zbus(out_args("response", "results"))]
    #[allow(clippy::too_many_arguments)]
    async fn screenshot(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(connection)] _connection: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        if let Err(message) = validate_request_handle(&handle) {
            warn!(diagnostic = %message, "Screenshot request rejected");
            return portal_error();
        }
        if let Err(message) = validate_client_fields(&app_id, &parent_window) {
            warn!(diagnostic = %message, "Screenshot request rejected");
            return portal_error();
        }
        let _options = match parse_screenshot_options(&options) {
            Ok(parsed) => parsed,
            Err(message) => {
                warn!(diagnostic = %message, "Screenshot request rejected");
                return portal_error();
            }
        };

        let handle_path = handle.as_str().to_owned();
        let (id, rx) = self.shared.create_request();
        let request_interface = RequestInterface {
            shared: Arc::clone(&self.shared),
            id,
        };
        match server.at(handle.as_str(), request_interface).await {
            Ok(true) => {}
            Ok(false) => {
                self.shared.discard_request(id);
                warn!("Screenshot Request handle path is already registered");
                return portal_error();
            }
            Err(error) => {
                self.shared.discard_request(id);
                warn!(%error, "failed to export Screenshot Request object");
                return portal_error();
            }
        }

        if let Err(message) = self.shared.open_ui_request(id) {
            self.shared.discard_request(id);
            let _ = server
                .remove::<RequestInterface, _>(handle_path.as_str())
                .await;
            warn!(diagnostic = %message, "Screenshot overlay unavailable");
            return portal_error();
        }

        let outcome = match rx.await {
            Ok(outcome) => outcome,
            Err(_) => Outcome::Error("screenshot request dropped before completion".to_owned()),
        };
        let _ = server
            .remove::<RequestInterface, _>(handle_path.as_str())
            .await;
        response_for_outcome(outcome)
    }

    /// Pixel picking is outside the v1 Screenshot milestone; reply with the
    /// portal error response instead of crashing or hanging.
    #[zbus(out_args("response", "results"))]
    async fn pick_color(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let _ = (handle, app_id, parent_window, options);
        warn!("PickColor is not supported by this Screenshot milestone");
        portal_error()
    }

    #[zbus(property(emits_changed_signal = "false"), name = "AvailableTargets")]
    fn available_targets(&self) -> u32 {
        AVAILABLE_TARGETS
    }

    #[zbus(property(emits_changed_signal = "false"), name = "version")]
    fn version(&self) -> u32 {
        INTERFACE_VERSION
    }
}

/// Builds and runs the session D-Bus service until the session bus connection
/// is lost (`FR-PORTAL-012` requires a clean exit so activation can restart
/// the service).
pub async fn run_session_service() -> Result<(), String> {
    let config = crate::config::load_portal_config();
    let shared = Arc::new(ServiceShared::new(config.clone()));
    let state_store = Arc::new(StateStore::from_env());
    let dialog_coordinator = DialogCoordinator::new(config, state_store);
    let ui_runtime = Arc::new(PortalUiRuntime::new(
        Arc::downgrade(&shared),
        Arc::downgrade(&dialog_coordinator),
    ));
    shared.set_ui_runtime(Arc::clone(&ui_runtime));
    dialog_coordinator.set_ui_runtime(ui_runtime);
    let connection = Builder::session()
        .map_err(|error| format!("failed to open session bus builder: {error}"))?
        .name(SERVICE_NAME)
        .map_err(|error| format!("invalid D-Bus service name: {error}"))?
        .serve_at(
            OBJECT_PATH,
            FileChooserPortal {
                coordinator: Arc::clone(&dialog_coordinator),
            },
        )
        .map_err(|error| format!("failed to export FileChooser portal object: {error}"))?
        .serve_at(
            OBJECT_PATH,
            AccessPortal {
                coordinator: Arc::clone(&dialog_coordinator),
            },
        )
        .map_err(|error| format!("failed to export Access portal object: {error}"))?
        .serve_at(OBJECT_PATH, ScreenshotPortal { shared })
        .map_err(|error| format!("failed to export Screenshot portal object: {error}"))?
        .serve_at(OBJECT_PATH, SettingsPortal)
        .map_err(|error| format!("failed to export Settings portal object: {error}"))?
        .serve_at(OBJECT_PATH, OpenUriPortal)
        .map_err(|error| format!("failed to export OpenURI portal object: {error}"))?
        .serve_at(OBJECT_PATH, AppChooserPortal)
        .map_err(|error| format!("failed to export AppChooser portal object: {error}"))?
        .serve_at(OBJECT_PATH, NotificationPortal::new())
        .map_err(|error| format!("failed to export Notification portal object: {error}"))?
        .build()
        .await
        .map_err(|error| format!("failed to connect to session bus: {error}"))?;

    info!(service = SERVICE_NAME, "foxycat-portal service ready");
    connection.closed().await;
    warn!("session bus connection closed; exiting foxycat-portal");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(value: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).unwrap()
    }

    /// REQ: FR-PORTAL-002, FR-PORTAL-013 — standard options parse and unknown
    /// options or wrong types return errors.
    #[test]
    fn options_parse_and_validate() {
        let mut options = HashMap::new();
        options.insert("handle_token".to_owned(), option("token_1"));
        options.insert("modal".to_owned(), option(true));
        options.insert("interactive".to_owned(), option(false));
        options.insert("target".to_owned(), option(4u32));
        options.insert("permission_store_checked".to_owned(), option(true));
        let parsed = parse_screenshot_options(&options).unwrap();
        assert_eq!(parsed.handle_token.as_deref(), Some("token_1"));
        assert!(parsed.modal);
        assert!(!parsed.interactive);
        assert_eq!(parsed.target, Some(4));
        assert!(parsed.permission_store_checked);

        let mut unknown = HashMap::new();
        unknown.insert("bogus".to_owned(), option(true));
        assert!(parse_screenshot_options(&unknown).is_err());

        let mut wrong_type = HashMap::new();
        wrong_type.insert("modal".to_owned(), option("yes"));
        assert!(parse_screenshot_options(&wrong_type).is_err());

        let mut unsupported_target = HashMap::new();
        unsupported_target.insert("target".to_owned(), option(2u32));
        assert!(parse_screenshot_options(&unsupported_target).is_err());

        let mut bad_token = HashMap::new();
        bad_token.insert("handle_token".to_owned(), option("bad-token"));
        assert!(parse_screenshot_options(&bad_token).is_err());
    }

    /// REQ: FR-PORTAL-002, FR-PORTAL-012 — Request handle path validation only
    /// accepts paths under the portal request namespace.
    #[test]
    fn request_handle_path_is_restricted() {
        let good = OwnedObjectPath::try_from(
            "/org/freedesktop/portal/desktop/request/1_2/token".to_owned(),
        )
        .unwrap();
        assert!(validate_request_handle(&good).is_ok());
        let bad = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop".to_owned()).unwrap();
        assert!(validate_request_handle(&bad).is_err());
        let other = OwnedObjectPath::try_from("/tmp/request/x".to_owned()).unwrap();
        assert!(validate_request_handle(&other).is_err());
    }

    /// REQ: FR-PORTAL-013 — response mapping produces documented codes and
    /// the `uri` result only on success.
    #[test]
    fn response_codes_and_uri_result() {
        let (response, results) =
            response_for_outcome(Outcome::Success(std::path::PathBuf::from("/tmp/a b.png")));
        assert_eq!(response, 0);
        let uri = option_string(results.get("uri").unwrap()).unwrap();
        assert_eq!(uri, "file:///tmp/a%20b.png");

        let (response, results) = response_for_outcome(Outcome::Cancelled);
        assert_eq!(response, 1);
        assert!(results.is_empty());

        let (response, results) = response_for_outcome(Outcome::Error("failed".to_owned()));
        assert_eq!(response, 2);
        assert!(results.is_empty());
    }
}
