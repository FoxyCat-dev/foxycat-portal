//! PNG encoding and atomic screenshot storage (`SPEC-PORTAL-001`
//! FR-PORTAL-014).
//!
//! Screenshots are encoded as PNG and written to the configured directory with
//! a local-time `Screenshot_YYYY-MM-DD_HH-MM-SS.png` name. Collisions use a
//! numeric `_1`, `_2`, ... suffix. Files are written to a temporary file in the
//! destination directory and atomically renamed with no-replace semantics so
//! existing files are never overwritten and failed writes leave no partial
//! output.

use std::ffi::{CString, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::PortalConfig;
use png::{BitDepth, ColorType, Encoder};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Error type for screenshot encoding and storage.
#[derive(Debug)]
pub enum StoreError {
    InvalidDirectory(String),
    InvalidSelection(String),
    Encode(String),
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    Exhausted(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDirectory(message) => write!(f, "invalid screenshot directory: {message}"),
            Self::InvalidSelection(message) => write!(f, "invalid screenshot image: {message}"),
            Self::Encode(message) => write!(f, "PNG encoding failed: {message}"),
            Self::Io {
                action,
                path,
                source,
            } => write!(f, "failed to {action} {}: {source}", path.display()),
            Self::Exhausted(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Resolves the configured screenshot directory: an explicit absolute
/// `portal.toml` path, else `$XDG_PICTURES_DIR/Screenshots`, else
/// `$HOME/Pictures/Screenshots`.
pub fn resolve_save_directory(
    configured: Option<&Path>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, StoreError> {
    if let Some(directory) = configured {
        if !directory.is_absolute() {
            return Err(StoreError::InvalidDirectory(
                "save_directory must be an absolute path".to_owned(),
            ));
        }
        return Ok(directory.to_path_buf());
    }

    if let Some(pictures) = env("XDG_PICTURES_DIR") {
        let path = PathBuf::from(pictures);
        if path.is_absolute() && !path.as_os_str().is_empty() {
            return Ok(path.join("Screenshots"));
        }
    }

    let Some(home) = env("HOME") else {
        return Err(StoreError::InvalidDirectory(
            "HOME is not set and XDG_PICTURES_DIR is unavailable".to_owned(),
        ));
    };
    let home = PathBuf::from(home);
    if !home.is_absolute() || home.as_os_str().is_empty() {
        return Err(StoreError::InvalidDirectory(
            "HOME must be an absolute path".to_owned(),
        ));
    }
    Ok(home.join("Pictures").join("Screenshots"))
}

/// Resolves the screenshot directory from the loaded configuration and the
/// current process environment.
pub fn resolve_config_save_directory(config: &PortalConfig) -> Result<PathBuf, StoreError> {
    resolve_save_directory(config.screenshot.save_directory.as_deref(), |key| {
        std::env::var_os(key)
    })
}

/// Encodes RGBA8 pixels as PNG.
pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, StoreError> {
    if width == 0 || height == 0 {
        return Err(StoreError::InvalidSelection(
            "image dimensions must be non-zero".to_owned(),
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| StoreError::InvalidSelection("image dimensions overflow".to_owned()))?;
    if rgba.len() != expected {
        return Err(StoreError::InvalidSelection(format!(
            "RGBA buffer size {} does not match {width}x{height}",
            rgba.len()
        )));
    }

    let mut output = Vec::new();
    {
        let mut encoder = Encoder::new(&mut output, width, height);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|error| StoreError::Encode(error.to_string()))?;
        writer
            .write_image_data(rgba)
            .map_err(|error| StoreError::Encode(error.to_string()))?;
    }
    Ok(output)
}

/// Screenshot storage rooted at one absolute directory.
#[derive(Debug, Clone)]
pub struct ScreenshotStore {
    directory: PathBuf,
}

impl ScreenshotStore {
    pub fn new(directory: PathBuf) -> Result<Self, StoreError> {
        if !directory.is_absolute() {
            return Err(StoreError::InvalidDirectory(
                "screenshot directory must be absolute".to_owned(),
            ));
        }
        Ok(Self { directory })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Saves `png_bytes` with a local-time timestamp filename (`now` is
    /// injectable for tests).
    pub fn save_png(&self, png_bytes: &[u8], now: SystemTime) -> Result<PathBuf, StoreError> {
        let prefix = Self::timestamp_prefix(now)?;
        self.save_png_with_prefix(png_bytes, &prefix)
    }

    /// Saves `png_bytes` using `prefix` as the filename base. Used by
    /// [`Self::save_png`] and tests for deterministic collision checks.
    pub fn save_png_with_prefix(
        &self,
        png_bytes: &[u8],
        prefix: &str,
    ) -> Result<PathBuf, StoreError> {
        if prefix.is_empty() || prefix.contains('/') || prefix.contains('\0') {
            return Err(StoreError::InvalidSelection(
                "filename prefix is invalid".to_owned(),
            ));
        }
        fs::create_dir_all(&self.directory).map_err(|source| StoreError::Io {
            action: "create screenshot directory",
            path: self.directory.clone(),
            source,
        })?;
        let metadata = fs::metadata(&self.directory).map_err(|source| StoreError::Io {
            action: "inspect screenshot directory",
            path: self.directory.clone(),
            source,
        })?;
        if !metadata.is_dir() {
            return Err(StoreError::InvalidDirectory(format!(
                "{} is not a directory",
                self.directory.display()
            )));
        }

        let (temp_path, mut temp_file) = self.create_temp_file()?;
        let write_result = (|| -> Result<(), io::Error> {
            temp_file.write_all(png_bytes)?;
            temp_file.sync_all()?;
            Ok(())
        })();
        drop(temp_file);
        if let Err(source) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(StoreError::Io {
                action: "write temporary screenshot",
                path: temp_path,
                source,
            });
        }

        let mut suffix: u64 = 0;
        loop {
            let name = if suffix == 0 {
                format!("{prefix}.png")
            } else {
                format!("{prefix}_{suffix}.png")
            };
            let target = self.directory.join(name);
            match rename_noreplace(&temp_path, &target) {
                Ok(()) => {
                    sync_directory(&self.directory);
                    return Ok(target);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    suffix += 1;
                    if suffix > 100_000 {
                        let _ = fs::remove_file(&temp_path);
                        return Err(StoreError::Exhausted(format!(
                            "too many screenshot filename collisions for {prefix}"
                        )));
                    }
                }
                Err(source) => {
                    let _ = fs::remove_file(&temp_path);
                    return Err(StoreError::Io {
                        action: "publish screenshot",
                        path: target,
                        source,
                    });
                }
            }
        }
    }

    fn create_temp_file(&self) -> Result<(PathBuf, File), StoreError> {
        for _ in 0..64 {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = format!(".foxycat-portal-{}-{counter}.tmp", std::process::id());
            let path = self.directory.join(name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(&path)
            {
                Ok(file) => return Ok((path, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(StoreError::Io {
                        action: "create temporary screenshot",
                        path,
                        source,
                    });
                }
            }
        }
        Err(StoreError::Exhausted(
            "could not allocate a temporary screenshot file".to_owned(),
        ))
    }

    /// Formats a local timestamp filename base (`Screenshot_YYYY-MM-DD_HH-MM-SS`).
    pub fn timestamp_prefix(now: SystemTime) -> Result<String, StoreError> {
        let seconds = now
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as libc::time_t)
            .unwrap_or(0);
        let mut tm = libc::tm {
            tm_sec: 0,
            tm_min: 0,
            tm_hour: 0,
            tm_mday: 0,
            tm_mon: 0,
            tm_year: 0,
            tm_wday: 0,
            tm_yday: 0,
            tm_isdst: 0,
            tm_gmtoff: 0,
            tm_zone: std::ptr::null(),
        };
        // SAFETY: `tm` is a valid writable `libc::tm` and `localtime_r` writes
        // only into it.
        let result = unsafe { libc::localtime_r(&seconds, &mut tm) };
        if result.is_null() {
            return Err(StoreError::InvalidSelection(
                "could not convert timestamp to local time".to_owned(),
            ));
        }
        Ok(format_local_tm(&tm))
    }
}

fn format_local_tm(tm: &libc::tm) -> String {
    format!(
        "Screenshot_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Atomically renames `from` to `to` without replacing an existing `to`.
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let from_c = path_to_c_string(from)?;
    let to_c = path_to_c_string(to)?;
    // SAFETY: both pointers are valid NUL-terminated strings for the duration
    // of the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
    ) {
        // Fallback for filesystems/kernels without RENAME_NOREPLACE: hard-link
        // is atomic and also refuses to overwrite an existing target.
        fs::hard_link(from, to)?;
        let _ = fs::remove_file(from);
        return Ok(());
    }
    Err(error)
}

fn path_to_c_string(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))
}

fn sync_directory(directory: &Path) {
    // Best-effort durability for the directory entry; failure to fsync a
    // directory must not fail an otherwise published screenshot.
    if let Ok(file) = File::open(directory) {
        let _ = file.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foxycat_config::{Component, LoadOptions, load};
    use png::Decoder;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    /// REQ: FR-PORTAL-014 — configured absolute path wins; otherwise
    /// XDG_PICTURES_DIR/Screenshots; otherwise HOME/Pictures/Screenshots.
    #[test]
    fn resolves_default_and_configured_directories() {
        let configured = Path::new("/srv/shots");
        assert_eq!(
            resolve_save_directory(Some(configured), |_| None).unwrap(),
            configured
        );

        let env = |key: &str| match key {
            "XDG_PICTURES_DIR" => Some(OsString::from("/home/alice/Pictures")),
            "HOME" => Some(OsString::from("/home/alice")),
            _ => None,
        };
        assert_eq!(
            resolve_save_directory(None, env).unwrap(),
            PathBuf::from("/home/alice/Pictures/Screenshots")
        );

        let env_home_only = |key: &str| match key {
            "HOME" => Some(OsString::from("/home/alice")),
            _ => None,
        };
        assert_eq!(
            resolve_save_directory(None, env_home_only).unwrap(),
            PathBuf::from("/home/alice/Pictures/Screenshots")
        );

        let env_relative_xdg = |key: &str| match key {
            "XDG_PICTURES_DIR" => Some(OsString::from("Pictures")),
            "HOME" => Some(OsString::from("/home/alice")),
            _ => None,
        };
        assert_eq!(
            resolve_save_directory(None, env_relative_xdg).unwrap(),
            PathBuf::from("/home/alice/Pictures/Screenshots")
        );

        assert!(resolve_save_directory(Some(Path::new("relative")), |_| None).is_err());
        assert!(resolve_save_directory(None, |_| None).is_err());
    }

    /// REQ: FR-PORTAL-011, FR-PORTAL-014 — config schema directory resolution
    /// integrates with foxycat-config loaded values.
    #[test]
    fn config_directory_resolution_uses_loaded_schema() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config/foxycat");
        fs::create_dir_all(&config_dir).unwrap();
        let shots = dir.path().join("shots");
        fs::write(
            config_dir.join("portal.toml"),
            format!(
                "[screenshot]\nsave_directory = {:?}\n",
                shots.to_string_lossy()
            ),
        )
        .unwrap();
        let options = LoadOptions::new(Component::Portal)
            .with_system_dir(dir.path().join("etc"))
            .with_xdg_config_home(dir.path().join("config"));
        let loaded = load::<PortalConfig>(&options);
        assert!(!loaded.has_errors());
        assert_eq!(
            resolve_config_save_directory(&loaded.config).unwrap(),
            shots
        );
    }

    /// REQ: FR-PORTAL-014 — timestamp filenames use local time format and are
    /// collision-safe with numeric suffixes without overwriting.
    #[test]
    fn saves_unique_timestamped_files_without_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScreenshotStore::new(dir.path().join("Pictures/Screenshots")).unwrap();
        let png = encode_png_rgba(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]).unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let first = store.save_png(&png, now).unwrap();
        let second = store.save_png(&png, now).unwrap();

        let first_name = first.file_name().unwrap().to_string_lossy();
        let second_name = second.file_name().unwrap().to_string_lossy();
        assert!(first_name.starts_with("Screenshot_"));
        assert!(first_name.ends_with(".png"));
        assert!(first_name.len() >= "Screenshot_2027-01-15_08-00-00.png".len());
        assert_ne!(first, second);
        assert!(second_name.ends_with("_1.png"));
        assert_eq!(fs::read(&first).unwrap(), png);
        assert_eq!(fs::read(&second).unwrap(), png);

        // No temporary files are left behind.
        let names: Vec<_> = fs::read_dir(store.directory())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2);
        assert!(
            names
                .iter()
                .all(|name| !name.to_string_lossy().starts_with('.'))
        );
    }

    /// REQ: FR-PORTAL-014 — format_local_tm produces readable timestamp names.
    #[test]
    fn formats_local_timestamp() {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = 126;
        tm.tm_mon = 11;
        tm.tm_mday = 28;
        tm.tm_hour = 9;
        tm.tm_min = 5;
        tm.tm_sec = 7;
        assert_eq!(format_local_tm(&tm), "Screenshot_2026-12-28_09-05-07");
    }

    /// REQ: FR-PORTAL-013, FR-PORTAL-014 — PNG encodes the exact RGBA pixels.
    #[test]
    fn encodes_valid_png_pixels() {
        let pixels = vec![
            255, 10, 20, 255, // red-ish
            0, 0, 0, 255, // black
            1, 2, 3, 4, // alpha preserved
        ];
        let bytes = encode_png_rgba(3, 1, &pixels).unwrap();
        let decoder = Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut buffer = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buffer).unwrap();
        assert_eq!(info.width, 3);
        assert_eq!(info.height, 1);
        assert_eq!(info.color_type, ColorType::Rgba);
        assert_eq!(&buffer[..info.buffer_size()], &pixels[..]);
        assert!(encode_png_rgba(0, 1, &[]).is_err());
        assert!(encode_png_rgba(2, 2, &[0; 4]).is_err());
    }

    /// REQ: FR-PORTAL-014 — I/O/permission errors return an error and leave no
    /// partial file.
    #[test]
    fn write_errors_leave_no_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file where a directory is expected fails before writing.
        let not_dir = dir.path().join("not-dir");
        fs::write(&not_dir, b"x").unwrap();
        let store = ScreenshotStore::new(not_dir).unwrap();
        assert!(
            store
                .save_png_with_prefix(b"data", "Screenshot_test")
                .is_err()
        );

        // Read-only directory fails to create the temporary file.
        let readonly = dir.path().join("readonly");
        fs::create_dir(&readonly).unwrap();
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();
        let store = ScreenshotStore::new(readonly.clone()).unwrap();
        let result = store.save_png_with_prefix(b"data", "Screenshot_test");
        // Root ignores permission bits; accept either error or success, but
        // assert no `.tmp` partial file remains and any output is complete.
        let entries: Vec<_> = fs::read_dir(&readonly)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            entries
                .iter()
                .all(|name| !name.to_string_lossy().ends_with(".tmp"))
        );
        if let Ok(path) = result {
            assert_eq!(fs::read(path).unwrap(), b"data");
        }
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755)).unwrap();
    }
}
