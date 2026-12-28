//! FoxyCat xdg-desktop-portal backend (`SPEC-PORTAL-001`).
//!
//! Current milestones: Screenshot backend (`FR-PORTAL-013`, `FR-PORTAL-014`)
//! with configuration, atomic screenshot storage, iced/foxycat-ui layer-shell
//! overlay and Wayland screencopy capture, plus read-only appearance Settings
//! (`FR-PORTAL-008`), OpenURI handler launch (`FR-PORTAL-007`) and desktop
//! Notification forwarding (`FR-PORTAL-015`).

pub mod capture;
pub mod config;
pub mod geometry;
pub mod locale;
pub mod notification;
pub mod open_uri;
pub mod portal;
pub mod screenshot;
pub mod service;
pub mod settings;
pub mod storage;
pub mod ui;
