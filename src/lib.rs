//! FoxyCat xdg-desktop-portal backend (`SPEC-PORTAL-001`).
//!
//! Current milestone: Screenshot backend (`FR-PORTAL-013`, `FR-PORTAL-014`)
//! with configuration, atomic screenshot storage, iced/foxycat-ui layer-shell
//! overlay and Wayland screencopy capture.

pub mod capture;
pub mod config;
pub mod geometry;
pub mod locale;
pub mod portal;
pub mod screenshot;
pub mod service;
pub mod storage;
pub mod ui;
