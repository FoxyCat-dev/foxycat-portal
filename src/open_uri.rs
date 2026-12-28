//! OpenURI portal backend (`SPEC-PORTAL-001` FR-PORTAL-007).
//!
//! Validates supported URI schemes and launches the default XDG handler
//! through `xdg-open` without shell interpolation. Requests run on a worker
//! thread so the D-Bus executor stays responsive.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use foxycat_ui::dnd::path_from_uri;
use futures::channel::oneshot;
use tracing::{debug, warn};
use zbus::{
    interface,
    zvariant::{OwnedObjectPath, OwnedValue},
};

use crate::portal::{
    option_string, validate_client_fields, validate_handle_token, validate_request_handle,
};

pub const OPEN_URI_INTERFACE: &str = "org.freedesktop.impl.portal.OpenURI";
const MAX_URI_LEN: usize = 8192;
const MAX_TOKEN_LEN: usize = 8192;
const HANDLER_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UriScheme {
    Http,
    Https,
    Mailto,
    File,
}

impl UriScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Mailto => "mailto",
            Self::File => "file",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpenUriOptions {
    pub handle_token: Option<String>,
    pub writable: bool,
    pub ask: bool,
    pub activation_token: Option<String>,
}

/// Parses and validates standard OpenURI options; unknown or mistyped options
/// are rejected as malformed.
pub fn parse_open_uri_options(
    options: &HashMap<String, OwnedValue>,
) -> Result<OpenUriOptions, String> {
    let mut parsed = OpenUriOptions::default();
    for (key, value) in options {
        match key.as_str() {
            "handle_token" => {
                let token = option_string(value)?;
                validate_handle_token(&token)?;
                parsed.handle_token = Some(token);
            }
            "writable" => {
                parsed.writable =
                    bool::try_from(value).map_err(|_| "writable must be a boolean".to_owned())?;
            }
            "ask" => {
                parsed.ask =
                    bool::try_from(value).map_err(|_| "ask must be a boolean".to_owned())?;
            }
            "activation_token" => {
                let token = option_string(value)?;
                if token.len() > MAX_TOKEN_LEN || token.chars().any(char::is_control) {
                    return Err("activation_token is invalid or too long".to_owned());
                }
                parsed.activation_token = Some(token);
            }
            other => return Err(format!("unknown OpenURI option {other:?}")),
        }
    }
    Ok(parsed)
}

fn valid_percent_encoding(uri: &str) -> bool {
    let bytes = uri.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

/// Validates an RFC 3986 URI and returns its supported scheme class.
pub fn validate_uri(uri: &str) -> Result<UriScheme, String> {
    if uri.is_empty() || uri.len() > MAX_URI_LEN {
        return Err("URI is empty or too long".to_owned());
    }
    if !uri.is_ascii()
        || uri.bytes().any(|byte| {
            byte <= 0x20
                || byte == 0x7f
                || matches!(
                    byte,
                    b'\\' | b'"' | b'<' | b'>' | b'^' | b'`' | b'{' | b'|' | b'}'
                )
        })
    {
        return Err("URI contains invalid characters".to_owned());
    }
    if !valid_percent_encoding(uri) {
        return Err("URI has malformed percent-encoding".to_owned());
    }
    let Some((scheme, rest)) = uri.split_once(':') else {
        return Err("URI is missing a scheme".to_owned());
    };
    let mut scheme_bytes = scheme.bytes();
    let Some(first) = scheme_bytes.next() else {
        return Err("URI is missing a scheme".to_owned());
    };
    if !first.is_ascii_alphabetic()
        || !scheme_bytes
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    {
        return Err("URI scheme is malformed".to_owned());
    }
    let scheme = scheme.to_ascii_lowercase();
    match scheme.as_str() {
        "http" | "https" => {
            let Some(after_slashes) = rest.strip_prefix("//") else {
                return Err("web URI is missing an authority".to_owned());
            };
            let authority_end = after_slashes
                .find(['/', '?', '#'])
                .unwrap_or(after_slashes.len());
            if authority_end == 0 {
                return Err("web URI is missing a host".to_owned());
            }
            Ok(if scheme == "https" {
                UriScheme::Https
            } else {
                UriScheme::Http
            })
        }
        "mailto" => {
            if rest.is_empty() {
                return Err("mailto URI is missing a recipient".to_owned());
            }
            Ok(UriScheme::Mailto)
        }
        "file" => {
            let path = path_from_uri(uri).map_err(|_| "malformed file URI".to_owned())?;
            if !path.exists() {
                return Err("file URI does not point to an existing path".to_owned());
            }
            Ok(UriScheme::File)
        }
        _ => Err("unsupported URI scheme".to_owned()),
    }
}

/// Launches `uri` with `program` as a direct argument (never through a
/// shell), waiting briefly to detect immediate handler failures.
pub(crate) fn launch_program(program: &Path, uri: &str) -> Result<(), String> {
    let mut child = Command::new(program)
        .arg(uri)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("failed to launch URI handler: {error}"))?;
    let deadline = Instant::now() + HANDLER_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("URI handler exited with {status}")),
            Ok(None) if Instant::now() >= deadline => {
                // The handler is still running; reap it asynchronously so the
                // request does not block on a long-lived application.
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok(());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => return Err(format!("failed to wait for URI handler: {error}")),
        }
    }
}

/// Runs `xdg-open` for `uri` on a worker thread and resolves asynchronously.
pub async fn launch_uri_async(uri: String) -> Result<(), String> {
    let (sender, receiver) = oneshot::channel();
    std::thread::Builder::new()
        .name("foxycat-portal-open-uri".to_owned())
        .spawn(move || {
            let result = launch_program(Path::new("xdg-open"), &uri);
            let _ = sender.send(result);
        })
        .map_err(|error| format!("failed to start URI handler worker: {error}"))?;
    receiver
        .await
        .map_err(|_| "URI handler worker dropped before replying".to_owned())?
}

#[derive(Debug, Default)]
pub struct OpenUriPortal;

#[interface(name = "org.freedesktop.impl.portal.OpenURI")]
impl OpenUriPortal {
    /// Validates and asynchronously opens a supported URI through XDG
    /// default-handler lookup.
    #[zbus(name = "OpenURI", out_args("response", "results"))]
    async fn open_uri(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        uri: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        if let Err(message) = validate_request_handle(&handle) {
            warn!(diagnostic = %message, "OpenURI request rejected");
            return (2, HashMap::new());
        }
        if let Err(message) = validate_client_fields(&app_id, &parent_window) {
            warn!(diagnostic = %message, "OpenURI request rejected");
            return (2, HashMap::new());
        }
        if let Err(message) = parse_open_uri_options(&options) {
            warn!(diagnostic = %message, "OpenURI request rejected");
            return (2, HashMap::new());
        }
        let scheme = match validate_uri(&uri) {
            Ok(scheme) => scheme,
            Err(message) => {
                warn!(diagnostic = %message, "OpenURI request rejected");
                return (2, HashMap::new());
            }
        };
        match launch_uri_async(uri).await {
            Ok(()) => {
                debug!(scheme = scheme.as_str(), "OpenURI request launched");
                (0, HashMap::new())
            }
            Err(message) => {
                warn!(scheme = scheme.as_str(), diagnostic = %message, "OpenURI request failed");
                (2, HashMap::new())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use zbus::zvariant::Value;

    fn option(value: impl Into<Value<'static>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).unwrap()
    }

    /// REQ: FR-PORTAL-007 — supported URI schemes validate and unsupported or
    /// malformed URIs are rejected.
    #[test]
    fn validates_supported_and_malformed_uris() {
        assert_eq!(
            validate_uri("http://example.org/path").unwrap(),
            UriScheme::Http
        );
        assert_eq!(
            validate_uri("https://example.org/a?b=c%20d").unwrap(),
            UriScheme::Https
        );
        assert_eq!(
            validate_uri("mailto:user@example.org").unwrap(),
            UriScheme::Mailto
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc 1.txt");
        fs::write(&file, "x").unwrap();
        let file_uri = foxycat_ui::dnd::file_uri_from_path(&file).unwrap();
        assert_eq!(validate_uri(&file_uri).unwrap(), UriScheme::File);

        assert!(validate_uri("").is_err());
        assert!(validate_uri("not a uri").is_err());
        assert!(validate_uri("ftp://example.org/file").is_err());
        assert!(validate_uri("https://").is_err());
        assert!(validate_uri("https://example.org/bad space").is_err());
        assert!(validate_uri("https://example.org/bad%zz").is_err());
        assert!(validate_uri("file:///definitely/not/here").is_err());
    }

    /// REQ: FR-PORTAL-002, FR-PORTAL-007 — options parse standard keys and
    /// reject unknown keys or wrong types.
    #[test]
    fn parses_open_uri_options() {
        let mut options = HashMap::new();
        options.insert("handle_token".to_owned(), option("tok_1"));
        options.insert("writable".to_owned(), option(true));
        options.insert("ask".to_owned(), option(false));
        options.insert("activation_token".to_owned(), option("token"));
        let parsed = parse_open_uri_options(&options).unwrap();
        assert_eq!(parsed.handle_token.as_deref(), Some("tok_1"));
        assert!(parsed.writable);
        assert!(!parsed.ask);
        assert_eq!(parsed.activation_token.as_deref(), Some("token"));

        let mut unknown = HashMap::new();
        unknown.insert("bogus".to_owned(), option(true));
        assert!(parse_open_uri_options(&unknown).is_err());

        let mut bad_type = HashMap::new();
        bad_type.insert("writable".to_owned(), option("yes"));
        assert!(parse_open_uri_options(&bad_type).is_err());

        let mut bad_token = HashMap::new();
        bad_token.insert("handle_token".to_owned(), option("not-valid"));
        assert!(parse_open_uri_options(&bad_token).is_err());
    }

    /// REQ: FR-PORTAL-007, FR-PORTAL-012 — the handler receives the URI as a
    /// single literal argument (no shell interpolation), and launch failures
    /// are reported as errors.
    #[test]
    fn launches_handler_without_shell_interpolation() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.txt");
        let script = dir.path().join("fake-open");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n%s\\n' \"$#\" \"$1\" > '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let marker = dir.path().join("should-not-exist");
        let marker_text = marker.display().to_string().replace(' ', "%20");
        let uri = format!("https://example.org/a;b?c=$(touch%20{marker_text})");
        launch_program(&script, &uri).unwrap();
        let recorded = fs::read_to_string(&log).unwrap();
        assert_eq!(recorded, format!("1\n{uri}\n"));
        assert!(!marker.exists());

        let failing = dir.path().join("fail-open");
        fs::write(&failing, "#!/bin/sh\nexit 7\n").unwrap();
        fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(launch_program(&failing, &uri).is_err());
    }
}
