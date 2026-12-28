//! Packaging, descriptor/configuration routing and activation file tests
//! (`SPEC-PORTAL-001` FR-PORTAL-001).
//!
//! The source packaging files are validated directly, `make install-files` is
//! exercised into a temporary DESTDIR, and (when `xdg-desktop-portal` and
//! `make` are installed) a real frontend is started on a private D-Bus bus to
//! confirm that `XDG_CURRENT_DESKTOP=FoxyCat` selects `foxycat-portals.conf`
//! and routes portal interfaces to the FoxyCat backend.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use zbus::Connection;
use zbus::zvariant::{OwnedValue, Value};

const MANIFEST_DIR: &str = env!("CARGO_MANIFEST_DIR");
const PORTAL_BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.foxycat";

fn repo_path(relative: &str) -> PathBuf {
    Path::new(MANIFEST_DIR).join(relative)
}

fn parse_ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut current = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current = line[1..line.len() - 1].to_owned();
            sections.entry(current.clone()).or_default();
        } else if let Some((key, value)) = line.split_once('=') {
            sections
                .entry(current.clone())
                .or_default()
                .insert(key.trim().to_owned(), value.trim().to_owned());
        }
    }
    sections
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// REQ: FR-PORTAL-001 — packaging sources declare the correct portal name,
/// supported interfaces, FoxyCat scope, preferred portal config and matching
/// D-Bus-activatable systemd user unit.
#[test]
fn packaging_sources_match_portal_contract() {
    let descriptor = fs::read_to_string(repo_path("packaging/foxycat.portal")).unwrap();
    let descriptor = parse_ini(&descriptor);
    let portal = descriptor.get("portal").expect("[portal] section");
    assert_eq!(portal.get("DBusName").unwrap(), PORTAL_BUS_NAME);
    let interfaces: BTreeSet<String> = split_list(portal.get("Interfaces").unwrap())
        .into_iter()
        .collect();
    let required: BTreeSet<String> = [
        "org.freedesktop.impl.portal.FileChooser",
        "org.freedesktop.impl.portal.OpenURI",
        "org.freedesktop.impl.portal.Settings",
        "org.freedesktop.impl.portal.Access",
        "org.freedesktop.impl.portal.Screenshot",
        "org.freedesktop.impl.portal.Notification",
        "org.freedesktop.impl.portal.AppChooser",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(interfaces, required);
    let use_in = split_list(portal.get("UseIn").unwrap());
    assert!(
        use_in
            .iter()
            .any(|desktop| desktop.eq_ignore_ascii_case("foxycat")),
        "UseIn must select FoxyCat desktop"
    );

    let portals_conf = fs::read_to_string(repo_path("packaging/foxycat-portals.conf")).unwrap();
    let config = parse_ini(&portals_conf);
    let preferred = config.get("preferred").expect("[preferred] section");
    assert_eq!(
        preferred.get("default").map(String::as_str),
        Some("foxycat")
    );

    let service = fs::read_to_string(repo_path("packaging/foxycat-portal.service")).unwrap();
    let service = parse_ini(&service);
    let unit = service.get("Unit").expect("[Unit] section");
    assert!(
        unit.get("Description")
            .is_some_and(|description| !description.is_empty())
    );
    assert!(
        unit.get("PartOf")
            .is_some_and(|value| value.contains("graphical-session.target"))
    );
    let service_section = service.get("Service").expect("[Service] section");
    assert_eq!(
        service_section.get("Type").map(String::as_str),
        Some("dbus")
    );
    assert_eq!(
        service_section.get("BusName").map(String::as_str),
        Some(PORTAL_BUS_NAME)
    );
    assert_eq!(
        service_section.get("ExecStart").map(String::as_str),
        Some("/usr/libexec/foxycat-portal")
    );
    assert!(
        service_section.get("Restart").map(String::as_str) == Some("no"),
        "D-Bus activated backend should not restart on its own"
    );

    let makefile = fs::read_to_string(repo_path("Makefile")).unwrap();
    for required in [
        "packaging/foxycat.portal",
        "packaging/foxycat-portals.conf",
        "packaging/foxycat-portal.service",
        "packaging/org.freedesktop.impl.portal.desktop.foxycat.service",
        "$(DATADIR)/dbus-1/services",
        "$(DATADIR)/xdg-desktop-portal/portals",
        "$(DATADIR)/xdg-desktop-portal",
        "$(SYSTEMD_USER_UNIT_DIR)",
        "$(LIBEXECDIR)/foxycat-portal",
    ] {
        assert!(
            makefile.contains(required),
            "Makefile is missing install wiring for {required}"
        );
    }

    let dbus_service = fs::read_to_string(repo_path(
        "packaging/org.freedesktop.impl.portal.desktop.foxycat.service",
    ))
    .unwrap();
    let dbus_service = parse_ini(&dbus_service);
    let service = dbus_service
        .get("D-BUS Service")
        .expect("[D-BUS Service] section");
    assert_eq!(
        service.get("Name").map(String::as_str),
        Some(PORTAL_BUS_NAME)
    );
    assert_eq!(
        service.get("Exec").map(String::as_str),
        Some("/usr/libexec/foxycat-portal")
    );
    assert_eq!(
        service.get("SystemdService").map(String::as_str),
        Some("foxycat-portal.service")
    );
}

struct ProcessGuard(Child);

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_private_bus(config_dir: &Path) -> (ProcessGuard, String) {
    let config_path = config_dir.join("bus.conf");
    fs::write(
        &config_path,
        "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>\n<policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>\n",
    )
    .unwrap();
    let mut daemon = Command::new("dbus-daemon")
        .arg("--nofork")
        .arg("--print-address=1")
        .arg(format!("--config-file={}", config_path.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon must be installed");
    let mut address = String::new();
    BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    (ProcessGuard(daemon), address.trim().to_owned())
}

fn find_frontend() -> Option<PathBuf> {
    for candidate in [
        "/usr/libexec/xdg-desktop-portal",
        "/usr/lib/xdg-desktop-portal",
    ] {
        let path = Path::new(candidate);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    None
}

async fn wait_for_name(connection: &Connection, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = connection
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetNameOwner",
                &(name,),
            )
            .await;
        if reply.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{name} did not appear on the bus"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn extract_u32(value: &OwnedValue) -> Option<u32> {
    let mut current: &Value<'_> = value;
    loop {
        match current {
            Value::U32(number) => return Some(*number),
            Value::Value(inner) => current = inner,
            _ => return None,
        }
    }
}

/// REQ: FR-PORTAL-001 — `make install-files` installs the descriptor, portal
/// config and systemd user unit into their standard XDG/systemd locations,
/// and a real `xdg-desktop-portal` frontend with
/// `XDG_CURRENT_DESKTOP=FoxyCat` selects `foxycat-portals.conf` and routes
/// portals (Settings and OpenURI/AppChooser) to the FoxyCat backend.
#[test]
fn packaging_installs_and_routes_through_real_frontend() {
    let has_make = Command::new("make")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    let Some(frontend_bin) = find_frontend() else {
        eprintln!("skipping real xdg-desktop-portal routing test: frontend not installed");
        return;
    };
    if !has_make {
        eprintln!("skipping packaging install test: make is not installed");
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let dest = temp.path().join("dest");
    let output = Command::new("make")
        .arg("install-files")
        .arg(format!("DESTDIR={}", dest.display()))
        .arg("PREFIX=/usr")
        .current_dir(MANIFEST_DIR)
        .output()
        .expect("run make install-files");
    assert!(
        output.status.success(),
        "make install-files failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let installed_portal = dest.join("usr/share/xdg-desktop-portal/portals/foxycat.portal");
    let installed_conf = dest.join("usr/share/xdg-desktop-portal/foxycat-portals.conf");
    let installed_unit = dest.join("usr/lib/systemd/user/foxycat-portal.service");
    let installed_dbus_service =
        dest.join("usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.foxycat.service");
    let installed_exec = dest.join("usr/libexec/foxycat-portal");
    for path in [&installed_portal, &installed_conf, &installed_unit] {
        assert!(path.is_file(), "missing installed file {}", path.display());
    }
    assert!(
        installed_dbus_service.is_file(),
        "missing installed file {}",
        installed_dbus_service.display()
    );
    assert_eq!(
        fs::read_to_string(&installed_dbus_service).unwrap(),
        fs::read_to_string(repo_path(
            "packaging/org.freedesktop.impl.portal.desktop.foxycat.service"
        ))
        .unwrap()
    );
    assert_eq!(
        fs::read_to_string(&installed_portal).unwrap(),
        fs::read_to_string(repo_path("packaging/foxycat.portal")).unwrap()
    );
    assert_eq!(
        fs::read_to_string(&installed_conf).unwrap(),
        fs::read_to_string(repo_path("packaging/foxycat-portals.conf")).unwrap()
    );
    assert_eq!(
        fs::read_to_string(&installed_unit).unwrap(),
        fs::read_to_string(repo_path("packaging/foxycat-portal.service")).unwrap()
    );
    // Simulate installing the built binary where the unit's ExecStart points.
    fs::create_dir_all(installed_exec.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_foxycat-portal"), &installed_exec).unwrap();
    fs::set_permissions(&installed_exec, fs::Permissions::from_mode(0o755)).unwrap();

    // Validate unit syntax offline with `systemd-analyze verify` when available.
    // The host does not have /usr/libexec/foxycat-portal installed, so point a
    // temporary copy's ExecStart at the DESTDIR executable; the exact unit's
    // ExecStart is asserted above.
    let has_systemd_analyze = Command::new("systemd-analyze")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if has_systemd_analyze {
        let verify_dir = temp.path().join("systemd-verify");
        fs::create_dir_all(&verify_dir).unwrap();
        let verify_unit = verify_dir.join("foxycat-portal.service");
        let unit_text = fs::read_to_string(&installed_unit).unwrap();
        let verify_text = unit_text
            .lines()
            .map(|line| {
                if line.starts_with("ExecStart=") {
                    format!("ExecStart={}", installed_exec.display())
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&verify_unit, verify_text).unwrap();
        let verify = Command::new("systemd-analyze")
            .args(["verify", "--user", "--man=no"])
            .arg(&verify_unit)
            .output()
            .expect("run systemd-analyze verify");
        assert!(
            verify.status.success(),
            "systemd-analyze verify rejected foxycat-portal.service:\n{}{}",
            String::from_utf8_lossy(&verify.stdout),
            String::from_utf8_lossy(&verify.stderr)
        );
    }

    let (bus_guard, address) = spawn_private_bus(temp.path());
    let _bus = bus_guard;
    let config_home = temp.path().join("config");
    let state_home = temp.path().join("state");
    let cache_home = temp.path().join("cache");
    let data_home = temp.path().join("home-data");
    for directory in [&config_home, &state_home, &cache_home, &data_home] {
        fs::create_dir_all(directory).unwrap();
    }
    let frontend_log_path = temp.path().join("frontend.log");
    let frontend_log = fs::File::create(&frontend_log_path).unwrap();
    let frontend_log_err = frontend_log.try_clone().unwrap();

    let base_env = |command: &mut Command| {
        command
            .env("DBUS_SESSION_BUS_ADDRESS", &address)
            .env("XDG_DATA_HOME", &data_home)
            .env(
                "XDG_DATA_DIRS",
                format!("{}:/usr/share", dest.join("usr/share").display()),
            )
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_CONFIG_DIRS", temp.path().join("etc/xdg"))
            .env("XDG_STATE_HOME", &state_home)
            .env("XDG_CACHE_HOME", &cache_home)
            .env("XDG_CURRENT_DESKTOP", "FoxyCat")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("RUST_LOG", "warn")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET");
    };

    let mut backend_command = Command::new(&installed_exec);
    base_env(&mut backend_command);
    backend_command.stdout(Stdio::null()).stderr(Stdio::null());
    let _backend = ProcessGuard(backend_command.spawn().expect("spawn backend"));

    let mut frontend_command = Command::new(&frontend_bin);
    base_env(&mut frontend_command);
    frontend_command
        .arg("--verbose")
        .env("RUST_LOG", "xdg-desktop-portal=debug")
        .stdout(Stdio::from(frontend_log))
        .stderr(Stdio::from(frontend_log_err));
    let _frontend = ProcessGuard(frontend_command.spawn().expect("spawn frontend"));

    zbus::block_on(async {
        let connection = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        wait_for_name(&connection, PORTAL_BUS_NAME).await;
        wait_for_name(&connection, "org.freedesktop.portal.Desktop").await;
        std::thread::sleep(Duration::from_millis(500));

        let introspection = connection
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .await
            .expect("frontend introspection")
            .body()
            .deserialize::<String>()
            .unwrap();
        for interface in [
            "org.freedesktop.portal.Settings",
            "org.freedesktop.portal.FileChooser",
            "org.freedesktop.portal.OpenURI",
            "org.freedesktop.portal.Screenshot",
            "org.freedesktop.portal.Notification",
        ] {
            assert!(
                introspection.contains(&format!("<interface name=\"{interface}\">")),
                "frontend did not export {interface}:\n{introspection}"
            );
        }

        let reply = connection
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.Settings"),
                "Read",
                &("org.freedesktop.appearance", "color-scheme"),
            )
            .await
            .expect("public Settings.Read through frontend");
        let value = reply.body().deserialize::<OwnedValue>().unwrap();
        assert_eq!(
            extract_u32(&value),
            Some(1),
            "FoxyCat backend appearance setting was not routed"
        );
    });

    let log = fs::read_to_string(&frontend_log_path).unwrap();
    assert!(
        log.contains("foxycat-portals.conf") && log.contains("for desktop 'foxycat'"),
        "frontend did not use foxycat-portals.conf:\n{log}"
    );
    for backend in [
        "FileChooser",
        "Settings",
        "Access",
        "Notification",
        "Screenshot",
        "AppChooser",
    ] {
        let line = format!("Using foxycat.portal for org.freedesktop.impl.portal.{backend}");
        assert!(
            log.contains(&line),
            "frontend did not route {backend} to foxycat backend:\n{log}"
        );
    }
    for public in [
        "FileChooser",
        "OpenURI",
        "Settings",
        "Screenshot",
        "Notification",
    ] {
        let line = format!("Providing portal org.freedesktop.portal.{public}");
        assert!(
            log.contains(&line),
            "frontend did not export portal {public} through foxycat backend:\n{log}"
        );
    }
    assert!(
        !log.contains("Choosing foxycat.portal"),
        "foxycat routing fell back to deprecated UseIn instead of portals.conf:\n{log}"
    );
}
