//! FoxyCat xdg-desktop-portal backend (`SPEC-PORTAL-001`).
//!
//! Current milestones: Screenshot backend (`FR-PORTAL-013`, `FR-PORTAL-014`)
//! with configuration, atomic screenshot storage, iced/foxycat-ui layer-shell
//! overlay and Wayland screencopy capture; FileChooser (`FR-PORTAL-004..006`)
//! with iced xdg-shell dialogs and persistent state (`FR-PORTAL-011`); Access
//! confirmation dialogs (`FR-PORTAL-009`); read-only appearance Settings
//! (`FR-PORTAL-008`), OpenURI handler launch (`FR-PORTAL-007`, plus a minimal
//! AppChooser compatibility backend for current xdg-desktop-portal routing)
//! and desktop Notification forwarding (`FR-PORTAL-015`).

pub mod access;
pub mod app_chooser;
pub mod capture;
pub mod choices;
pub mod config;
pub mod dialog_portal;
pub mod dialog_service;
pub mod dialog_ui;
pub mod file_chooser;
pub mod geometry;
pub mod locale;
pub mod notification;
pub mod open_uri;
pub mod portal;
pub(crate) mod portal_ui;
pub mod screenshot;
pub mod service;
pub mod settings;
pub mod state;
pub mod storage;
pub mod ui;
