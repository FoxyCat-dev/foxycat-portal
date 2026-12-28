//! D-Bus service integration tests for the FoxyCat portal backends
//! (`SPEC-PORTAL-001` FR-PORTAL-001/002/007/008/012/013/015).
//!
//! A private `dbus-daemon --session` is started for each test so these tests do
//! not depend on or disturb the developer's session bus.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, interface};

const SERVICE: &str = "org.freedesktop.impl.portal.desktop.foxycat";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENSHOT_IFACE: &str = "org.freedesktop.impl.portal.Screenshot";
const SETTINGS_IFACE: &str = "org.freedesktop.impl.portal.Settings";
const OPEN_URI_IFACE: &str = "org.freedesktop.impl.portal.OpenURI";
const APP_CHOOSER_IFACE: &str = "org.freedesktop.impl.portal.AppChooser";
const FILE_CHOOSER_IFACE: &str = "org.freedesktop.impl.portal.FileChooser";
const ACCESS_IFACE: &str = "org.freedesktop.impl.portal.Access";
const NOTIFICATION_IFACE: &str = "org.freedesktop.impl.portal.Notification";
const DESKTOP_NOTIFICATIONS_SERVICE: &str = "org.freedesktop.Notifications";
const DESKTOP_NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";

struct Harness {
    dbus_daemon: Child,
    portal: Child,
    connection: Connection,
    bus_address: String,
    _temp: tempfile::TempDir,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.portal.kill();
        let _ = self.portal.wait();
        let _ = self.dbus_daemon.kill();
        let _ = self.dbus_daemon.wait();
    }
}

fn spawn_private_bus() -> (Child, String) {
    // Use a minimal private bus configuration without service directories so
    // tests never auto-activate services on the developer's desktop session.
    let mut config = tempfile::NamedTempFile::new().expect("temp dbus config");
    write!(
        config,
        "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
         <busconfig>\n\
           <type>session</type>\n\
           <listen>unix:tmpdir=/tmp</listen>\n\
           <auth>EXTERNAL</auth>\n\
           <policy context=\"default\">\n\
             <allow send_destination=\"*\" eavesdrop=\"true\"/>\n\
             <allow eavesdrop=\"true\"/>\n\
             <allow own=\"*\"/>\n\
           </policy>\n\
         </busconfig>\n"
    )
    .expect("write dbus config");
    let config_path = config.path().to_owned();
    let mut daemon = Command::new("dbus-daemon")
        .arg("--nofork")
        .arg("--print-address=1")
        .arg(format!("--config-file={}", config_path.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon must be installed for portal integration tests");
    let stdout = daemon.stdout.take().expect("dbus-daemon stdout");
    let mut reader = BufReader::new(stdout);
    let mut address = String::new();
    reader.read_line(&mut address).expect("read dbus address");
    drop(config);
    let address = address.trim().to_owned();
    assert!(
        address.starts_with("unix:"),
        "unexpected bus address {address}"
    );
    (daemon, address)
}

fn start_portal(bus_address: &str, config_home: &Path, envs: &[(&str, String)]) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_foxycat-portal"));
    command
        .env("DBUS_SESSION_BUS_ADDRESS", bus_address)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_STATE_HOME", config_home.join("state"))
        .env("RUST_LOG", "error")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    command.spawn().expect("spawn foxycat-portal")
}

async fn connect_and_wait_for_service(bus_address: &str) -> Connection {
    let connection = zbus::connection::Builder::address(bus_address)
        .expect("valid bus address")
        .build()
        .await
        .expect("connect test client to private bus");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = connection
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetNameOwner",
                &(SERVICE,),
            )
            .await;
        if reply.is_ok() {
            return connection;
        }
        assert!(
            Instant::now() < deadline,
            "portal service did not acquire {SERVICE}: {reply:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn harness_with_env(envs: &[(&str, String)]) -> Harness {
    let (dbus_daemon, address) = spawn_private_bus();
    let temp = tempfile::tempdir().expect("tempdir");
    let portal = start_portal(&address, temp.path(), envs);
    let connection = zbus::block_on(connect_and_wait_for_service(&address));
    Harness {
        dbus_daemon,
        portal,
        connection,
        bus_address: address,
        _temp: temp,
    }
}

fn harness() -> Harness {
    harness_with_env(&[])
}

async fn get_property(connection: &Connection, interface: &str, name: &str) -> OwnedValue {
    let reply = connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(interface, name),
        )
        .await
        .expect("Properties.Get reply");
    reply
        .body()
        .deserialize::<OwnedValue>()
        .expect("property value")
}

async fn call_screenshot(
    connection: &Connection,
    handle: &str,
    options: HashMap<String, OwnedValue>,
) -> (u32, HashMap<String, OwnedValue>) {
    let path = ObjectPath::try_from(handle).expect("valid handle object path");
    let body = (path, "org.example.App", "", options);
    let reply = connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(SCREENSHOT_IFACE),
            "Screenshot",
            &body,
        )
        .await
        .expect("Screenshot D-Bus call");
    reply
        .body()
        .deserialize::<(u32, HashMap<String, OwnedValue>)>()
        .expect("Screenshot response tuple")
}

/// REQ: FR-PORTAL-001, FR-PORTAL-002, FR-PORTAL-013 — service owns the
/// expected bus name/object path, exposes Screenshot methods/properties with
/// the installed portal signatures, and returns portal error response 2 when
/// no Wayland display is available while staying alive for further requests.
#[test]
fn dbus_service_exposes_screenshot_and_handles_errors_without_display() {
    zbus::block_on(async {
        let fixture = harness();
        let connection = &fixture.connection;

        let targets = get_property(connection, SCREENSHOT_IFACE, "AvailableTargets").await;
        assert_eq!(u32::try_from(&targets).unwrap(), 1 | 4);
        let version = get_property(connection, SCREENSHOT_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 3);

        let introspection = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .expect("Introspect reply")
            .body()
            .deserialize::<String>()
            .expect("Introspect string");
        assert!(
            introspection.contains("<interface name=\"org.freedesktop.impl.portal.Screenshot\">")
        );
        assert!(introspection.contains("<method name=\"Screenshot\">"));
        assert!(introspection.contains("<arg name=\"handle\" type=\"o\" direction=\"in\"/>"));
        assert!(introspection.contains("<arg name=\"app_id\" type=\"s\" direction=\"in\"/>"));
        assert!(introspection.contains("<arg name=\"options\" type=\"a{sv}\" direction=\"in\"/>"));
        assert!(introspection.contains("<arg name=\"response\" type=\"u\" direction=\"out\"/>"));
        assert!(introspection.contains("<arg name=\"results\" type=\"a{sv}\" direction=\"out\"/>"));
        assert!(
            introspection
                .contains("<property name=\"AvailableTargets\" type=\"u\" access=\"read\">")
        );
        assert!(introspection.contains("<property name=\"version\" type=\"u\" access=\"read\">"));

        // Valid request without a Wayland display -> portal error 2.
        let mut options = HashMap::new();
        options.insert(
            "handle_token".to_owned(),
            OwnedValue::try_from(Value::from("token1")).unwrap(),
        );
        options.insert(
            "modal".to_owned(),
            OwnedValue::try_from(Value::from(true)).unwrap(),
        );
        let (response, results) = call_screenshot(
            connection,
            "/org/freedesktop/portal/desktop/request/1_2/token1",
            options,
        )
        .await;
        assert_eq!(response, 2);
        assert!(results.is_empty());

        // Invalid options and invalid handle path return error 2 without
        // crashing or blocking other requests.
        let mut bad_options = HashMap::new();
        bad_options.insert(
            "unknown_option".to_owned(),
            OwnedValue::try_from(Value::from(true)).unwrap(),
        );
        let (response, results) = call_screenshot(
            connection,
            "/org/freedesktop/portal/desktop/request/1_2/token2",
            bad_options,
        )
        .await;
        assert_eq!(response, 2);
        assert!(results.is_empty());

        let (response, results) =
            call_screenshot(connection, "/not/the/portal/request/path", HashMap::new()).await;
        assert_eq!(response, 2);
        assert!(results.is_empty());

        let (response, results) = call_screenshot(
            connection,
            "/org/freedesktop/portal/desktop/request/1_2/token3",
            HashMap::new(),
        )
        .await;
        assert_eq!(response, 2, "no display must produce portal error");
        assert!(results.is_empty());
        let _ = (&response, &results);

        // Concurrent requests are served independently.
        let first = call_screenshot(
            connection,
            "/org/freedesktop/portal/desktop/request/1_2/token4",
            HashMap::new(),
        );
        let second = call_screenshot(
            connection,
            "/org/freedesktop/portal/desktop/request/1_2/token5",
            HashMap::new(),
        );
        let (first, second) = futures::future::join(first, second).await;
        assert_eq!(first.0, 2);
        assert_eq!(second.0, 2);

        // PickColor method exists and reports error response.
        let path =
            ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_2/token6").unwrap();
        let reply = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some(SCREENSHOT_IFACE),
                "PickColor",
                &(
                    path,
                    "org.example.App",
                    "",
                    HashMap::<String, OwnedValue>::new(),
                ),
            )
            .await
            .expect("PickColor reply");
        let (response, results): (u32, HashMap<String, OwnedValue>) =
            reply.body().deserialize().unwrap();
        assert_eq!(response, 2);
        assert!(results.is_empty());

        // Still alive after all request errors.
        let targets = get_property(connection, SCREENSHOT_IFACE, "AvailableTargets").await;
        assert_eq!(u32::try_from(&targets).unwrap(), 5);
    });
}

/// REQ: FR-PORTAL-012 — losing the session bus connection makes the portal
/// exit cleanly so D-Bus activation can restart it.
#[test]
fn portal_exits_cleanly_when_session_bus_is_lost() {
    let mut fixture = harness();
    let _ = fixture.dbus_daemon.kill();
    let _ = fixture.dbus_daemon.wait();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match fixture.portal.try_wait().expect("try_wait portal") {
            Some(status) => {
                assert!(status.success(), "portal exit status was {status}");
                return;
            }
            None if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            None => panic!("foxycat-portal did not exit after session bus loss"),
        }
    }
}

fn ov(value: impl Into<Value<'static>>) -> OwnedValue {
    OwnedValue::try_from(value.into()).unwrap()
}

async fn call_open_uri(
    connection: &Connection,
    handle: &str,
    uri: &str,
    options: HashMap<String, OwnedValue>,
) -> zbus::Result<(u32, HashMap<String, OwnedValue>)> {
    let path = ObjectPath::try_from(handle).expect("valid handle object path");
    let reply = connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(OPEN_URI_IFACE),
            "OpenURI",
            &(path, "org.example.App", "", uri, options),
        )
        .await?;
    Ok(reply
        .body()
        .deserialize::<(u32, HashMap<String, OwnedValue>)>()
        .expect("OpenURI response tuple"))
}

/// REQ: FR-PORTAL-008 — the Settings backend serves appearance values from
/// the default theme, filters ReadAll namespaces, rejects unknown keys and
/// works without a Wayland display.
#[test]
fn settings_backend_exposes_appearance_values_without_display() {
    zbus::block_on(async {
        let fixture = harness();
        let connection = &fixture.connection;

        let version = get_property(connection, SETTINGS_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 1);
        let introspection = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .expect("Introspect reply")
            .body()
            .deserialize::<String>()
            .unwrap();
        assert!(
            introspection.contains("<interface name=\"org.freedesktop.impl.portal.Settings\">")
        );
        assert!(introspection.contains("<method name=\"ReadAll\">"));
        assert!(introspection.contains("<arg name=\"namespaces\" type=\"as\" direction=\"in\"/>"));
        assert!(introspection.contains("<method name=\"Read\">"));
        assert!(introspection.contains("<arg name=\"namespace\" type=\"s\" direction=\"in\"/>"));
        assert!(introspection.contains("<arg name=\"key\" type=\"s\" direction=\"in\"/>"));
        assert!(introspection.contains("<signal name=\"SettingChanged\">"));

        let reply = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some(SETTINGS_IFACE),
                "Read",
                &(APPEARANCE_NAMESPACE, "color-scheme"),
            )
            .await
            .expect("Read color-scheme");
        let scheme = reply.body().deserialize::<OwnedValue>().unwrap();
        assert_eq!(u32::try_from(&scheme).unwrap(), 1);

        let reply = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some(SETTINGS_IFACE),
                "Read",
                &(APPEARANCE_NAMESPACE, "contrast"),
            )
            .await
            .expect("Read contrast");
        let contrast = reply.body().deserialize::<OwnedValue>().unwrap();
        assert_eq!(u32::try_from(&contrast).unwrap(), 0);

        let reply = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some(SETTINGS_IFACE),
                "Read",
                &(APPEARANCE_NAMESPACE, "accent-color"),
            )
            .await
            .expect("Read accent-color");
        let accent = reply.body().deserialize::<OwnedValue>().unwrap();
        let fields = <zbus::zvariant::Structure<'_>>::try_from(&*accent)
            .unwrap()
            .into_fields();
        let (r, g, b, _) = foxycat_theme::Theme::default_theme()
            .colors
            .primary
            .channels_f64();
        assert_eq!(f64::try_from(&fields[0]).unwrap(), r);
        assert_eq!(f64::try_from(&fields[1]).unwrap(), g);
        assert_eq!(f64::try_from(&fields[2]).unwrap(), b);
        assert_eq!(fields.len(), 3);

        assert!(
            connection
                .call_method(
                    Some(SERVICE),
                    PATH,
                    Some(SETTINGS_IFACE),
                    "Read",
                    &(APPEARANCE_NAMESPACE, "missing-key"),
                )
                .await
                .is_err()
        );
        assert!(
            connection
                .call_method(
                    Some(SERVICE),
                    PATH,
                    Some(SETTINGS_IFACE),
                    "Read",
                    &("org.example.other", "color-scheme"),
                )
                .await
                .is_err()
        );

        let reply = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some(SETTINGS_IFACE),
                "ReadAll",
                &(Vec::<String>::new(),),
            )
            .await
            .expect("ReadAll all");
        let values = reply
            .body()
            .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
            .unwrap();
        let appearance = values
            .get(APPEARANCE_NAMESPACE)
            .expect("appearance namespace");
        assert_eq!(appearance.len(), 3);
        assert!(appearance.contains_key("color-scheme"));
        assert!(appearance.contains_key("accent-color"));
        assert!(appearance.contains_key("contrast"));

        let reply = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some(SETTINGS_IFACE),
                "ReadAll",
                &(vec!["org.example.*".to_owned()],),
            )
            .await
            .expect("ReadAll filtered");
        let values = reply
            .body()
            .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
            .unwrap();
        assert!(values.is_empty());

        let reply = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some(SETTINGS_IFACE),
                "ReadAll",
                &(vec!["org.freedesktop.*".to_owned()],),
            )
            .await
            .expect("ReadAll glob");
        let values = reply
            .body()
            .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
            .unwrap();
        assert!(values.contains_key(APPEARANCE_NAMESPACE));

        // Still responsive after errors.
        let version = get_property(connection, SETTINGS_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 1);
    });
}

/// REQ: FR-PORTAL-007 — OpenURI launches supported schemes asynchronously via
/// `xdg-open` without shell interpolation, validates options/handles, reports
/// handler failures as response 2, and keeps serving other requests.
#[test]
fn open_uri_backend_launches_supported_schemes_and_reports_errors() {
    let work = tempfile::tempdir().expect("work tempdir");
    let bin = work.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = work.path().join("xdg-open.log");
    let script = bin.join("xdg-open");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n%s\\n' \"$#\" \"$1\" >> '{}'\ncase \"$1\" in *fail*) exit 3;; esac\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let fixture = harness_with_env(&[
        ("PATH", path),
        ("FOXYCAT_TEST_OPEN_LOG", log.display().to_string()),
    ]);

    zbus::block_on(async {
        let connection = &fixture.connection;
        let introspection = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .expect("Introspect reply")
            .body()
            .deserialize::<String>()
            .unwrap();
        assert!(introspection.contains("<interface name=\"org.freedesktop.impl.portal.OpenURI\">"));
        assert!(introspection.contains("<method name=\"OpenURI\">"));
        assert!(introspection.contains("<arg name=\"uri\" type=\"s\" direction=\"in\"/>"));
        assert!(introspection.contains("<arg name=\"response\" type=\"u\" direction=\"out\"/>"));
        assert!(introspection.contains("<arg name=\"results\" type=\"a{sv}\" direction=\"out\"/>"));

        let handle = "/org/freedesktop/portal/desktop/request/1_2/open1";
        let http_uri = "https://example.org/path?q=a%20b";
        let (response, results) = call_open_uri(connection, handle, http_uri, HashMap::new())
            .await
            .expect("OpenURI http call");
        assert_eq!(response, 0);
        assert!(results.is_empty());

        let mailto_uri = "mailto:user@example.org";
        let (response, _) = call_open_uri(connection, handle, mailto_uri, HashMap::new())
            .await
            .expect("OpenURI mailto call");
        assert_eq!(response, 0);

        let local_file = work.path().join("note.txt");
        fs::write(&local_file, "hello").unwrap();
        let file_uri = foxycat_ui::dnd::file_uri_from_path(&local_file).unwrap();
        let (response, _) = call_open_uri(connection, handle, &file_uri, HashMap::new())
            .await
            .expect("OpenURI file call");
        assert_eq!(response, 0);

        let mut options = HashMap::new();
        options.insert("handle_token".to_owned(), ov("open_2"));
        options.insert("writable".to_owned(), ov(false));
        options.insert("ask".to_owned(), ov(false));
        options.insert("activation_token".to_owned(), ov("token"));
        let weird_uri_base = "https://example.org/a;b?c=$(touch%20";
        let marker = work.path().join("owned");
        let marker_text = marker.display().to_string().replace(' ', "%20");
        let weird_uri = format!("{weird_uri_base}{marker_text})");
        let (response, _) = call_open_uri(connection, handle, &weird_uri, options)
            .await
            .expect("OpenURI literal URI call");
        assert_eq!(response, 0);
        assert!(!marker.exists(), "URI must never be executed by a shell");

        let recorded = fs::read_to_string(&log).unwrap();
        for uri in [http_uri, mailto_uri, file_uri.as_str(), weird_uri.as_str()] {
            assert!(
                recorded
                    .lines()
                    .collect::<Vec<_>>()
                    .chunks(2)
                    .any(|pair| { pair == ["1", uri] }),
                "handler did not receive literal single argument {uri}: {recorded:?}"
            );
        }

        let before_errors = recorded.len();
        let mut unknown_options = HashMap::new();
        unknown_options.insert("not_an_option".to_owned(), ov(true));
        for (handle, uri, options) in [
            (handle, "ftp://example.org/file", HashMap::new()),
            (handle, "not-a-uri", HashMap::new()),
            (handle, "https://", HashMap::new()),
            (handle, "https://example.org/bad%zz", HashMap::new()),
            (handle, "file:///definitely/not/a/real/file", HashMap::new()),
            (handle, "https://example.org/fail", HashMap::new()),
            (
                "/not/the/portal/request/path",
                "https://example.org/a",
                HashMap::new(),
            ),
            (handle, "https://example.org/a", unknown_options),
        ] {
            let (response, results) = call_open_uri(connection, handle, uri, options)
                .await
                .expect("OpenURI rejected call");
            assert_eq!(response, 2, "URI {uri} should fail");
            assert!(results.is_empty());
        }
        let after_errors = fs::read_to_string(&log).unwrap();
        assert_eq!(before_errors, recorded.len());
        let added = after_errors
            .strip_prefix(&recorded)
            .expect("handler log is append-only");
        assert_eq!(
            added.lines().collect::<Vec<_>>(),
            vec!["1", "https://example.org/fail"],
            "only valid URI with failing handler should reach xdg-open"
        );

        // Concurrent calls resolve independently through worker threads.
        let (first, second) = futures::future::join(
            call_open_uri(
                connection,
                handle,
                "https://example.org/one",
                HashMap::new(),
            ),
            call_open_uri(
                connection,
                handle,
                "https://example.org/two",
                HashMap::new(),
            ),
        )
        .await;
        assert_eq!(first.unwrap().0, 0);
        assert_eq!(second.unwrap().0, 0);

        // Other interfaces still work without a Wayland display.
        let version = get_property(connection, SETTINGS_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 1);
    });
}

#[derive(Debug, Clone)]
struct NotifyCall {
    app_name: String,
    replaces_id: u32,
    app_icon: String,
    summary: String,
    body: String,
    actions: Vec<String>,
    hints: HashMap<String, OwnedValue>,
    expire_timeout: i32,
}

#[derive(Clone)]
struct MockNotifications {
    next_id: Arc<AtomicU32>,
    calls: Arc<Mutex<Vec<NotifyCall>>>,
    closed: Arc<Mutex<Vec<u32>>>,
    fail: Arc<AtomicBool>,
}

impl MockNotifications {
    fn new() -> Self {
        Self {
            next_id: Arc::new(AtomicU32::new(100)),
            calls: Arc::new(Mutex::new(Vec::new())),
            closed: Arc::new(Mutex::new(Vec::new())),
            fail: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[interface(name = "org.freedesktop.Notifications")]
impl MockNotifications {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> zbus::fdo::Result<u32> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("forced failure".to_owned()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.calls.lock().unwrap().push(NotifyCall {
            app_name: app_name.to_owned(),
            replaces_id,
            app_icon: app_icon.to_owned(),
            summary: summary.to_owned(),
            body: body.to_owned(),
            actions,
            hints,
            expire_timeout,
        });
        Ok(id)
    }

    async fn close_notification(&self, id: u32) -> zbus::fdo::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("forced failure".to_owned()));
        }
        self.closed.lock().unwrap().push(id);
        Ok(())
    }
}

async fn start_mock_notifications(address: &str) -> (Connection, MockNotifications) {
    let mock = MockNotifications::new();
    let connection = zbus::connection::Builder::address(address)
        .expect("valid mock bus address")
        .name(DESKTOP_NOTIFICATIONS_SERVICE)
        .expect("valid notification service name")
        .serve_at(DESKTOP_NOTIFICATIONS_PATH, mock.clone())
        .expect("serve mock notification interface")
        .build()
        .await
        .expect("start mock notification service");
    (connection, mock)
}

async fn call_add_notification(
    connection: &Connection,
    app_id: &str,
    id: &str,
    notification: HashMap<String, OwnedValue>,
) -> zbus::Result<()> {
    connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(NOTIFICATION_IFACE),
            "AddNotification",
            &(app_id, id, notification),
        )
        .await
        .map(|_| ())
}

async fn call_remove_notification(
    connection: &Connection,
    app_id: &str,
    id: &str,
) -> zbus::Result<()> {
    connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(NOTIFICATION_IFACE),
            "RemoveNotification",
            &(app_id, id),
        )
        .await
        .map(|_| ())
}

/// REQ: FR-PORTAL-003, FR-PORTAL-012, FR-PORTAL-015 — notifications forward
/// fields/priority/icon to org.freedesktop.Notifications, replace same-id
/// notifications, close on remove, ignore unsupported fields, report service
/// failures as errors without crashing, and remain in-memory only.
#[test]
fn notification_backend_forwards_replaces_and_removes_notifications() {
    zbus::block_on(async {
        let fixture = harness();
        let connection = &fixture.connection;

        let version = get_property(connection, NOTIFICATION_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 2);
        let supported = get_property(connection, NOTIFICATION_IFACE, "SupportedOptions").await;
        let supported = HashMap::<String, OwnedValue>::try_from(supported).unwrap();
        assert!(supported.is_empty());
        let introspection = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .expect("Introspect reply")
            .body()
            .deserialize::<String>()
            .unwrap();
        assert!(
            introspection.contains("<interface name=\"org.freedesktop.impl.portal.Notification\">")
        );
        assert!(introspection.contains("<method name=\"AddNotification\">"));
        assert!(introspection.contains("<method name=\"RemoveNotification\">"));
        assert!(
            introspection
                .contains("<property name=\"SupportedOptions\" type=\"a{sv}\" access=\"read\">")
        );

        let mut notification = HashMap::new();
        notification.insert("title".to_owned(), ov("Build finished"));
        notification.insert("body".to_owned(), ov("All tests passed"));
        notification.insert("priority".to_owned(), ov("high"));
        notification.insert("icon".to_owned(), ov("dialog-information"));
        notification.insert("buttons".to_owned(), ov("ignored"));
        notification.insert("default-action".to_owned(), ov("ignored"));

        // No notification service on the private bus: method fails cleanly.
        assert!(
            call_add_notification(
                connection,
                "org.example.App",
                "notification-1",
                notification.clone()
            )
            .await
            .is_err()
        );
        let version = get_property(connection, NOTIFICATION_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 2);

        let (_mock_connection, mock) = start_mock_notifications(&fixture.bus_address).await;

        call_add_notification(
            connection,
            "org.example.App",
            "notification-1",
            notification.clone(),
        )
        .await
        .expect("first AddNotification");
        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].app_name, "org.example.App");
        assert_eq!(calls[0].replaces_id, 0);
        assert_eq!(calls[0].app_icon, "dialog-information");
        assert_eq!(calls[0].summary, "Build finished");
        assert_eq!(calls[0].body, "All tests passed");
        assert!(calls[0].actions.is_empty());
        assert_eq!(calls[0].expire_timeout, -1);
        assert_eq!(u8::try_from(&calls[0].hints["urgency"]).unwrap(), 2);

        notification.insert("title".to_owned(), ov("Replaced title"));
        notification.insert("priority".to_owned(), ov("low"));
        call_add_notification(
            connection,
            "org.example.App",
            "notification-1",
            notification.clone(),
        )
        .await
        .expect("replacement AddNotification");
        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].replaces_id, 100);
        assert_eq!(calls[1].summary, "Replaced title");
        assert_eq!(u8::try_from(&calls[1].hints["urgency"]).unwrap(), 0);

        notification.insert("title".to_owned(), ov("Other app"));
        call_add_notification(
            connection,
            "org.example.Other",
            "notification-1",
            notification,
        )
        .await
        .expect("other app AddNotification");
        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2].replaces_id, 0);
        assert_eq!(calls[2].app_name, "org.example.Other");

        // Unknown IDs are a no-op success.
        call_remove_notification(connection, "org.example.App", "unknown")
            .await
            .expect("remove unknown notification");
        assert!(mock.closed.lock().unwrap().is_empty());

        call_remove_notification(connection, "org.example.Other", "notification-1")
            .await
            .expect("remove other app notification");
        assert_eq!(*mock.closed.lock().unwrap(), vec![102]);
        call_remove_notification(connection, "org.example.Other", "notification-1")
            .await
            .expect("remove already removed notification");
        assert_eq!(*mock.closed.lock().unwrap(), vec![102]);

        call_remove_notification(connection, "org.example.App", "notification-1")
            .await
            .expect("remove replaced notification");
        assert_eq!(*mock.closed.lock().unwrap(), vec![102, 101]);

        // Service-side failures propagate as D-Bus errors and leave the backend alive.
        mock.fail.store(true, Ordering::SeqCst);
        assert!(
            call_add_notification(
                connection,
                "org.example.Fail",
                "notification-fail",
                HashMap::new()
            )
            .await
            .is_err()
        );
        let version = get_property(connection, NOTIFICATION_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 2);
        mock.fail.store(false, Ordering::SeqCst);
        call_remove_notification(connection, "org.example.Fail", "notification-fail")
            .await
            .expect("failed add left no mapping");
    });
}

async fn call_file_chooser(
    connection: &Connection,
    method: &str,
    handle: &str,
    title: &str,
    options: HashMap<String, OwnedValue>,
) -> zbus::Result<(u32, HashMap<String, OwnedValue>)> {
    let path = ObjectPath::try_from(handle).expect("valid handle object path");
    let reply = connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(FILE_CHOOSER_IFACE),
            method,
            &(path, "org.example.App", "", title, options),
        )
        .await?;
    Ok(reply
        .body()
        .deserialize::<(u32, HashMap<String, OwnedValue>)>()
        .expect("FileChooser response tuple"))
}

async fn call_access(
    connection: &Connection,
    handle: &str,
    title: &str,
    subtitle: &str,
    body: &str,
    options: HashMap<String, OwnedValue>,
) -> zbus::Result<(u32, HashMap<String, OwnedValue>)> {
    let path = ObjectPath::try_from(handle).expect("valid handle object path");
    let reply = connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(ACCESS_IFACE),
            "AccessDialog",
            &(path, "org.example.App", "", title, subtitle, body, options),
        )
        .await?;
    Ok(reply
        .body()
        .deserialize::<(u32, HashMap<String, OwnedValue>)>()
        .expect("Access response tuple"))
}

/// REQ: FR-PORTAL-002, FR-PORTAL-003, FR-PORTAL-004, FR-PORTAL-009,
/// FR-PORTAL-012 — FileChooser and Access interfaces expose the installed
/// backend signatures, validate inputs, return portal error response 2 when
/// no Wayland display is available, and leave the service responsive.
#[test]
fn file_chooser_and_access_backends_validate_without_display() {
    zbus::block_on(async {
        let fixture = harness();
        let connection = &fixture.connection;

        let introspection = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .expect("Introspect reply")
            .body()
            .deserialize::<String>()
            .unwrap();
        assert!(
            introspection.contains("<interface name=\"org.freedesktop.impl.portal.FileChooser\">")
        );
        assert!(introspection.contains("<method name=\"OpenFile\">"));
        assert!(introspection.contains("<method name=\"SaveFile\">"));
        assert!(introspection.contains("<interface name=\"org.freedesktop.impl.portal.Access\">"));
        assert!(introspection.contains("<method name=\"AccessDialog\">"));
        assert!(introspection.contains("<arg name=\"subtitle\" type=\"s\" direction=\"in\"/>"));
        assert!(introspection.contains("<arg name=\"options\" type=\"a{sv}\" direction=\"in\"/>"));
        assert!(introspection.contains("<arg name=\"response\" type=\"u\" direction=\"out\"/>"));

        let base_handle = "/org/freedesktop/portal/desktop/request/1_2/chooser";
        let mut open_options = HashMap::new();
        open_options.insert("handle_token".to_owned(), ov("chooser"));
        open_options.insert("multiple".to_owned(), ov(true));
        open_options.insert("modal".to_owned(), ov(true));
        let (response, results) =
            call_file_chooser(connection, "OpenFile", base_handle, "Open", open_options)
                .await
                .expect("OpenFile call");
        assert_eq!(response, 2, "no display must produce portal error");
        assert!(results.is_empty());

        let mut save_options = HashMap::new();
        save_options.insert("current_name".to_owned(), ov("report.txt"));
        let (response, results) =
            call_file_chooser(connection, "SaveFile", base_handle, "Save", save_options)
                .await
                .expect("SaveFile call");
        assert_eq!(response, 2);
        assert!(results.is_empty());

        // Bad handle, unknown option, malformed core option and mode-specific
        // option return response 2 without crashing.
        let (response, _) = call_file_chooser(
            connection,
            "OpenFile",
            "/not/the/portal/request/path",
            "Open",
            HashMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(response, 2);

        let mut unknown = HashMap::new();
        unknown.insert("unknown_option".to_owned(), ov(true));
        assert_eq!(
            call_file_chooser(connection, "OpenFile", base_handle, "Open", unknown)
                .await
                .unwrap()
                .0,
            2
        );

        let mut bad_modal = HashMap::new();
        bad_modal.insert("modal".to_owned(), ov("yes"));
        assert_eq!(
            call_file_chooser(connection, "OpenFile", base_handle, "Open", bad_modal)
                .await
                .unwrap()
                .0,
            2
        );

        let mut save_multiple = HashMap::new();
        save_multiple.insert("multiple".to_owned(), ov(true));
        assert_eq!(
            call_file_chooser(connection, "SaveFile", base_handle, "Save", save_multiple)
                .await
                .unwrap()
                .0,
            2
        );

        let access_handle = "/org/freedesktop/portal/desktop/request/1_2/access";
        let (response, results) = call_access(
            connection,
            access_handle,
            "Permission request",
            "Subtitle",
            "Long body",
            HashMap::new(),
        )
        .await
        .expect("AccessDialog call");
        assert_eq!(response, 2, "no display must produce portal error");
        assert!(results.is_empty());

        let (response, _) = call_access(
            connection,
            "/not/the/portal/request/path",
            "Title",
            "",
            "",
            HashMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(response, 2);

        let mut unknown_access = HashMap::new();
        unknown_access.insert("bogus".to_owned(), ov(true));
        assert_eq!(
            call_access(connection, access_handle, "Title", "", "", unknown_access)
                .await
                .unwrap()
                .0,
            2
        );

        let mut bad_access_modal = HashMap::new();
        bad_access_modal.insert("modal".to_owned(), ov("yes"));
        assert_eq!(
            call_access(connection, access_handle, "Title", "", "", bad_access_modal)
                .await
                .unwrap()
                .0,
            2
        );

        let huge_body = "x".repeat(70_000);
        assert_eq!(
            call_access(
                connection,
                access_handle,
                "Title",
                "",
                &huge_body,
                HashMap::new()
            )
            .await
            .unwrap()
            .0,
            2
        );

        // Other interfaces remain functional.
        let version = get_property(connection, SETTINGS_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 1);
    });
}

async fn call_app_chooser(
    connection: &Connection,
    handle: &str,
    choices: Vec<String>,
    options: HashMap<String, OwnedValue>,
) -> zbus::Result<(u32, HashMap<String, OwnedValue>)> {
    let path = ObjectPath::try_from(handle).expect("valid handle object path");
    let reply = connection
        .call_method(
            Some(SERVICE),
            PATH,
            Some(APP_CHOOSER_IFACE),
            "ChooseApplication",
            &(path, "org.example.App", "", choices, options),
        )
        .await?;
    Ok(reply
        .body()
        .deserialize::<(u32, HashMap<String, OwnedValue>)>()
        .expect("AppChooser response tuple"))
}

/// REQ: FR-PORTAL-002, FR-PORTAL-007 — the minimal AppChooser compatibility
/// backend validates requests, selects the last-used/first offered handler,
/// returns choice results without a display, and leaves the service healthy.
#[test]
fn app_chooser_backend_selects_offered_application_without_display() {
    zbus::block_on(async {
        let fixture = harness();
        let connection = &fixture.connection;
        let handle = "/org/freedesktop/portal/desktop/request/1_2/chooser";

        let introspection = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .expect("Introspect reply")
            .body()
            .deserialize::<String>()
            .unwrap();
        assert!(
            introspection.contains("<interface name=\"org.freedesktop.impl.portal.AppChooser\">")
        );
        assert!(introspection.contains("<method name=\"ChooseApplication\">"));
        assert!(introspection.contains("<method name=\"UpdateChoices\">"));

        let mut options = HashMap::new();
        options.insert("last_choice".to_owned(), ov("firefox"));
        options.insert("modal".to_owned(), ov(true));
        options.insert("content_type".to_owned(), ov("x-scheme-handler/https"));
        options.insert("uri".to_owned(), ov("https://example.org"));
        options.insert("activation_token".to_owned(), ov("tok"));
        let choices = vec!["chromium".to_owned(), "firefox".to_owned()];
        let (response, results) = call_app_chooser(connection, handle, choices.clone(), options)
            .await
            .expect("ChooseApplication call");
        assert_eq!(response, 0);
        assert_eq!(<&str>::try_from(&results["choice"]).unwrap(), "firefox");
        assert_eq!(
            <&str>::try_from(&results["activation_token"]).unwrap(),
            "tok"
        );

        let mut removed_last = HashMap::new();
        removed_last.insert("last_choice".to_owned(), ov("removed"));
        let (response, results) = call_app_chooser(connection, handle, choices, removed_last)
            .await
            .expect("ChooseApplication fallback call");
        assert_eq!(response, 0);
        assert_eq!(<&str>::try_from(&results["choice"]).unwrap(), "chromium");

        let (response, results) = call_app_chooser(connection, handle, Vec::new(), HashMap::new())
            .await
            .expect("ChooseApplication empty call");
        assert_eq!(response, 1);
        assert!(results.is_empty());

        let mut unknown = HashMap::new();
        unknown.insert("bogus".to_owned(), ov(true));
        assert_eq!(
            call_app_chooser(connection, handle, vec!["firefox".to_owned()], unknown)
                .await
                .unwrap()
                .0,
            2
        );
        assert_eq!(
            call_app_chooser(
                connection,
                "/not/the/portal/request/path",
                vec!["firefox".to_owned()],
                HashMap::new()
            )
            .await
            .unwrap()
            .0,
            2
        );

        let reply = connection
            .call_method(
                Some(SERVICE),
                PATH,
                Some(APP_CHOOSER_IFACE),
                "UpdateChoices",
                &(
                    ObjectPath::try_from(handle).unwrap(),
                    vec!["gimp".to_owned()],
                ),
            )
            .await
            .expect("UpdateChoices call");
        assert!(reply.body().is_empty());

        let version = get_property(connection, SETTINGS_IFACE, "version").await;
        assert_eq!(u32::try_from(&version).unwrap(), 1);
    });
}
