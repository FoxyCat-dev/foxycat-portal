//! End-to-end screenshot capture, PNG encoding and atomic save
//! (`SPEC-PORTAL-001` FR-PORTAL-013/014).

use std::path::PathBuf;
use std::time::SystemTime;

use crate::capture::{CaptureRequest, capture_screenshot};
use crate::config::ScreenshotConfig;
use crate::storage::{ScreenshotStore, encode_png_rgba, resolve_save_directory};

/// Captures the requested output/region as a Wayland client, encodes PNG and
/// atomically stores it in the configured screenshot directory.
///
/// Pixels and file contents are never logged. Any capture, encode or save
/// failure is returned as a diagnostic string and leaves no partial file.
pub fn capture_encode_save(
    request: &CaptureRequest,
    config: &ScreenshotConfig,
) -> Result<PathBuf, String> {
    let image = capture_screenshot(request).map_err(|error| error.to_string())?;
    let png = encode_png_rgba(image.width, image.height, &image.rgba)
        .map_err(|error| error.to_string())?;
    let directory = resolve_save_directory(config.save_directory.as_deref(), |key| {
        std::env::var_os(key)
    })
    .map_err(|error| error.to_string())?;
    let store = ScreenshotStore::new(directory).map_err(|error| error.to_string())?;
    store
        .save_png(&png, SystemTime::now())
        .map_err(|error| error.to_string())
}
