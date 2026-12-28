//! D-Bus service integration tests for the Screenshot backend
//! (`SPEC-PORTAL-001` FR-PORTAL-001/002/012/013).
//!
//! A private `dbus-daemon --session` is started for each test so these tests do
//! not depend on or disturb the developer's session bus.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use zbus::Connection;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const SERVICE: &str = "org.freedesktop.impl.portal.desktop.foxycat";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENSHOT_IFACE: &str = "org.freedesktop.impl.portal.Screenshot";

struct Harness {
    dbus_daemon: Child,
    portal: Child,
    connection: Connection,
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
    let mut daemon = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon must be installed for portal integration tests");
    let stdout = daemon.stdout.take().expect("dbus-daemon stdout");
    let mut reader = BufReader::new(stdout);
    let mut address = String::new();
    reader.read_line(&mut address).expect("read dbus address");
    let address = address.trim().to_owned();
    assert!(
        address.starts_with("unix:"),
        "unexpected bus address {address}"
    );
    (daemon, address)
}

fn start_portal(bus_address: &str, config_home: &Path) -> Child {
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

fn harness() -> Harness {
    let (dbus_daemon, address) = spawn_private_bus();
    let temp = tempfile::tempdir().expect("tempdir");
    let portal = start_portal(&address, temp.path());
    let connection = zbus::block_on(connect_and_wait_for_service(&address));
    Harness {
        dbus_daemon,
        portal,
        connection,
        _temp: temp,
    }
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
