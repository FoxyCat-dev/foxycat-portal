# foxycat-portal

FoxyCat's own `xdg-desktop-portal` backend implementing `SPEC-PORTAL-001` with FoxyCat UI/theme integration and lightweight permissive dependencies (no Qt/GTK).

## Current status

Current milestones: **FileChooser (`FR-PORTAL-004..006`)**, **Access (`FR-PORTAL-009`)**, **Screenshot (`FR-PORTAL-013`, `FR-PORTAL-014`)**, read-only appearance **Settings** (`FR-PORTAL-008`), **OpenURI** (`FR-PORTAL-007`) and **Notification** (`FR-PORTAL-015`), with configuration/state (`FR-PORTAL-011`), localization (`FR-PORTAL-010`) and D-Bus service foundations (`FR-PORTAL-001/002/012`).

Implemented:

- **D-Bus service (`FR-PORTAL-001/002/012`):** owns `org.freedesktop.impl.portal.desktop.foxycat` and exports the FileChooser, Access, Screenshot, Settings, OpenURI and Notification backend interfaces at `/org/freedesktop/portal/desktop`, plus a minimal AppChooser compatibility backend for current xdg-desktop-portal OpenURI routing. Handles requests asynchronously (concurrent D-Bus method tasks), validates handles and standard options (`handle_token`, `modal`, `interactive`, `target`, `permission_store_checked`), exports an `org.freedesktop.impl.portal.Request` object per Screenshot request for `Close()`, returns portal response codes `0` success / `1` cancelled / `2` error, and exits cleanly when the session bus connection is lost. `AvailableTargets = 1 | 4` (Screen, Area) and `version = 3`.
- **Screenshot overlay UI (`FR-PORTAL-003/013`):** an iced + `foxycat-ui` layer-shell daemon (`overlay` layer, keyboard interactivity `exclusive`, one surface per connected output, background runtime) with theme tokens, bundled FoxyCat icons, and en/ja localized labels. Offers **Select Area**, **Full Screen**, and **Cancel**; Escape and Cancel return response `1`; Select Area supports pointer drag clamped to the activated output; zero-size selection is cancelled. Before creating overlays it captures a frozen logical-orientation frame for every connected output, then renders that desktop preview under a translucent theme scrim with an un-dimmed selection cutout and accent border; this keeps the underlying desktop visible for selection even with opaque tiny-skia `wl_shm` surfaces. Overlay surfaces are closed and awaited before the final fresh capture, and queued interaction requests resolve independently while D-Bus calls remain asynchronous.
- **Wayland screencopy capture (`FR-PORTAL-013`):** captures the target output on a separate Wayland connection using `zwlr_screencopy_manager_v1`/`zwlr_screencopy_frame_v1` (matching the UI output by connector name or logical geometry), converts ARGB8888 `wl_shm` pixels to RGBA, rotates/flips the raw output-buffer frame into the compositor's logical orientation, then crops the selected logical region accounting for output scale. Encodes PNG so saved full-screen/area captures appear upright and match the preview regardless of output transform. Capture/protocol/encode/save errors return response `2` with diagnostics and no partial files.
- **Screenshot storage (`FR-PORTAL-014`):** saves PNGs to `[screenshot] save_directory` from `portal.toml` (absolute only), defaulting to `$XDG_PICTURES_DIR/Screenshots` then `$HOME/Pictures/Screenshots`; creates the directory, names files `Screenshot_YYYY-MM-DD_HH-MM-SS.png` (local time) with `_1`, `_2`, ... numeric collision suffixes, and writes via a temporary file + no-replace atomic rename so existing files are never overwritten. Returns the percent-encoded `file://` URI in the `uri` result.
- **Configuration/localization (`FR-PORTAL-010/011`):** `portal.toml` loads through `foxycat-config` (`/etc/foxycat/portal.toml` then `$XDG_CONFIG_HOME/foxycat/portal.toml`) with `[file_chooser] show_hidden` and `[screenshot] save_directory`; invalid configurations fall back to defaults with diagnostics. Locale resolution follows `SPEC-DM-001` FR-DM-018 (`LC_ALL` > `LC_MESSAGES` > `LANG`, `ja_JP.UTF-8` → `ja`, `C`/`POSIX`/unsupported → English) with en/ja screenshot catalogs.
- **Settings (`FR-PORTAL-008`):** serves read-only `org.freedesktop.impl.portal.Settings` (`Read`, `ReadAll`, `version = 1`) for `org.freedesktop.appearance` with `color-scheme = 1` (prefer dark), `accent-color = (ddd)` derived at call time from the default `foxycat-theme` primary color, and `contrast = 0`; `ReadAll` supports empty/all and trailing-`*` namespace filters; unknown namespaces/keys return standard D-Bus errors; works without a Wayland display.
- **OpenURI (`FR-PORTAL-007`):** serves `org.freedesktop.impl.portal.OpenURI` `OpenURI` with request-handle and standard option validation (`handle_token`, `writable`, `ask`, `activation_token`). Accepts `http`, `https`, `mailto` and existing local `file` URIs, rejects malformed/unsupported URIs, and launches the default XDG handler asynchronously through `xdg-open` on a worker thread with the URI as a single literal argument (no shell); success returns response `0`, handler/spawn failures return response `2`, and it works without a display. Current `xdg-desktop-portal` frontends route public OpenURI through their AppChooser backend interface, so a minimal `org.freedesktop.impl.portal.AppChooser` compatibility backend is also exposed: it validates options, returns the last-used/first offered handler as the `choice` result, and accepts `UpdateChoices`; this keeps OpenURI available without another desktop's portal backend.
- **Notification (`FR-PORTAL-015`):** serves `org.freedesktop.impl.portal.Notification` (`AddNotification`, `RemoveNotification`, `version = 2`, empty `SupportedOptions`) asynchronously. Maps `title`/`body` verbatim, `priority` (`low`/`normal`/`high`/`urgent`) to desktop urgency, and themed icon names (string or `(sv)` themed structures) to the notification icon; ignores unsupported fields/raw icon variants. Forwards to `org.freedesktop.Notifications` via `Notify`, replaces same `(app_id, id)` notifications through `replaces_id`, keeps an in-memory mapping, calls `CloseNotification` on remove, treats unknown IDs as no-op success, and returns a D-Bus error on service failures without crashing or requiring a display.
- **FileChooser (`FR-PORTAL-004/005/006/011`):** serves `OpenFile`/`SaveFile` asynchronously with per-request `Request` objects and concurrent dialogs. Parses standard options (`handle_token`, `accept_label`, `modal`, `multiple`, `directory`, `filters`, `current_filter`, `choices`, `current_folder`, `current_name`, `current_file`), validates glob/MIME filters and skips invalid entries gracefully, and encodes selected paths as percent-encoded `file://` URIs (`uris`, optional `current_filter`/`choices` results). FoxyCat-styled flat borderless BreezeDark-inspired dialogs (borderless surfaces, subtle borderless actions, dark input fields, secondary-blue selected rows and screenshot selection border, orange only for primary confirmations) provide sidebar places (Home + XDG user directories; Trash excluded), breadcrumb/editable location (Ctrl+L), async worker-thread directory listing with virtualized rows for large directories, hidden toggle (Ctrl+H, initialized from config), filter selector with All files, Save filename entry (prefilled `current_name` or localized Untitled), multiple selection (Ctrl/Shift+click, Ctrl+A), replace confirmation for existing Save targets, keyboard navigation (Escape/Enter/arrows/Home/End/Tab), clear listing errors, and atomic `state.toml` persistence of the last confirmed directory under `$XDG_STATE_HOME/foxycat-portal/`. SaveFile never creates or modifies the target file.
- **Access (`FR-PORTAL-009`):** serves `AccessDialog` with per-request `Request` objects and concurrent FoxyCat-styled normal xdg-shell dialogs; renders provided title/subtitle/body verbatim with a scrollable description, localized fallback Deny/Grant labels, optional themed/bundled icon, and serialized `choices` pickers. Grant returns response `0`, deny/Escape/close returns response `1` with selected `choices` (`a(ss)`), and Tab/Enter/Space operate the focused button.
- **State (`FR-PORTAL-011`):** `state.toml` resolves from `XDG_STATE_HOME`/`HOME`, loads missing/corrupt state as defaults with diagnostics, and writes the last file-chooser directory via temp file + atomic rename.
- **Shared UI components (`FR-COMMON-024/025`):** FileChooser/Access action buttons (with explicit keyboard focus rings via `ActionButtonOptions`), themed filename/location inputs, and generic cards/sidebar rows use `foxycat-ui::components`; Screenshot overlay chooser actions use icon+label `action_button`/`icon_label` and the shared card. Specialized screenshot preview, virtualized metadata rows, breadcrumb/row styling, and overlay scrim stay component-local on shared style primitives.
- **Dependencies (`NFR-PORTAL-001`):** `foxycat-config`, `foxycat-theme`, and `foxycat-ui` are consumed via a pinned `foxycat-common` git revision (`FR-COMMON-023`). The UI is built with `foxycat-ui`'s `tiny-skia` software renderer feature so GPU-less systems work.

Not yet in this milestone:

- PickColor (outside the v1 Screenshot requirement; currently replies with portal error response `2`).
- Live pointer-drag verification on a physical seat; nested compositor UI and private D-Bus checks are used in verification.

## Configuration

```toml
# /etc/foxycat/portal.toml or ~/.config/foxycat/portal.toml
[file_chooser]
show_hidden = false

[screenshot]
# Optional absolute path. Defaults to $XDG_PICTURES_DIR/Screenshots,
# falling back to $HOME/Pictures/Screenshots.
# save_directory = "/home/alice/Pictures/Screenshots"
```

Invalid values (for example a relative `save_directory`) produce diagnostics and fall back to built-in defaults through `foxycat-config`.

## Build and run

Requires Rust (edition 2024) and Wayland/xkbcommon development libraries, e.g. on Arch:

```sh
sudo pacman --needed -S pkgconf wayland libxkbcommon
cargo build
```

Run inside a FoxyCat Wayland session (normally via D-Bus activation/systemd user service once packaging is installed):

```sh
RUST_LOG=info cargo run
```

The service owns `org.freedesktop.impl.portal.desktop.foxycat` at `/org/freedesktop/portal/desktop`.

## Packaging and D-Bus activation

Packaging metadata lives under `packaging/`:

- `packaging/foxycat.portal` installs to `/usr/share/xdg-desktop-portal/portals/foxycat.portal` and declares `DBusName=org.freedesktop.impl.portal.desktop.foxycat`, the implemented backend interfaces (including the AppChooser compatibility interface), and `UseIn=foxycat`.
- `packaging/foxycat-portals.conf` installs to `/usr/share/xdg-desktop-portal/foxycat-portals.conf` with `[preferred] default=foxycat`; combined with `XDG_CURRENT_DESKTOP=FoxyCat` it selects FoxyCat as the preferred backend.
- `packaging/foxycat-portal.service` installs to `/usr/lib/systemd/user/foxycat-portal.service` as a D-Bus-activatable systemd user unit (`Type=dbus`, matching `BusName`, `ExecStart=/usr/libexec/foxycat-portal`).

`Makefile` targets:

```sh
make test                       # fmt check, clippy, tests
make install-files DESTDIR=...  # install descriptor, portals.conf, user unit
make install DESTDIR=...        # build release binary + install to /usr/libexec/foxycat-portal
make uninstall DESTDIR=...
```

`PREFIX`, `LIBEXECDIR`, `DATADIR`, `LIBDIR`, and `SYSTEMD_USER_UNIT_DIR` can be overridden for other distributions. The session should export `XDG_CURRENT_DESKTOP=FoxyCat` so xdg-desktop-portal reads `foxycat-portals.conf` and routes portals to this backend.

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Tests cover config/state defaults/validation/diagnostics and atomic persistence, screenshot storage defaults and collision/atomic behavior, PNG encode/decode, crop/transform geometry (scale, rotation, flip, clamping), logical-orientation capture/crop mapping, localization resolution/catalogs, option/handle validation, response codes/URI encoding, FileChooser option/filter/glob/places/listing/selection/Save-confirmation/no-write/URI tests, Access option/label/response/keyboard-focus tests, choice parsing/serialization, Settings appearance values/namespace filters/errors, OpenURI URI/option validation and shell-free handler launch, AppChooser option/choice selection, Notification field/priority/icon parsing and mapping, UI overlay state paths (preview completion/cancel/failure, Area drag/clamp/zero-size cancel, Full Screen, Escape/Cancel, primary fallback, per-output surface requests), dialog coordinator cancellation/failure paths, packaging source/`make install-files` checks, and real D-Bus tests under a private `dbus-daemon --session` (service name/path/introspection/properties, Screenshot/FileChooser/Access errors without a display, Settings appearance/ReadAll without a display, OpenURI launch with a controlled fake `xdg-open`, Notification forwarding/replacement/removal against a mock notification service, concurrent requests, and clean exit on bus loss). When `xdg-desktop-portal` is installed, the packaging test also starts the real frontend under a private bus and verifies `XDG_CURRENT_DESKTOP=FoxyCat` selects `foxycat-portals.conf`, routes Settings to FoxyCat, and exports OpenURI through the AppChooser compatibility backend.

Manual nested-compositor verification performed during development:

- Started `foxycat-wm --winit` in a private `XDG_RUNTIME_DIR` with the portal launched as a child, requested `Screenshot` over D-Bus, confirmed overlay pixels on the nested output with the live desktop preview dimmed by the scrim and visible around the chooser card, issued `org.freedesktop.impl.portal.Request.Close`, confirmed response `1`, and confirmed the post-close frame matched the pre-overlay background (overlay created and removed).
- Captured full and cropped frames through the portal's screencopy client against the nested compositor; verified logical-orientation output, 1280×700 full capture, 200×150 logical region crop, PNG save, and `Screenshot_...png` / `_1` / `_2` collision-safe filenames.
- Under nested `foxycat-wm --winit`, opened FileChooser and Access dialogs concurrently through the portal D-Bus object: compositor logs confirmed server-side decoration negotiation (`foxycat-portal` toplevels), rendered screenshots showed the flat borderless Open File chooser (sidebar/breadcrumb/file list/filter/actions) and Permission Request dialog (scrollable body, custom Deny/Grant labels) together, and `Request.Close` resolved both requests with response `1` and removed the windows.
- The Screenshot overlay and FileChooser/Access dialogs share a single `iced_exwlshell` runtime (`portal_ui`) because `iced_exwlshell` stores its Wayland connection in a process-wide static; in one nested session process requested Screenshot, closed it with response `1`, then opened FileChooser and Access dialogs and closed both with `Request.Close`, confirming all surface kinds work together without a second runtime panic.

## License

MIT — see [LICENSE](LICENSE).
