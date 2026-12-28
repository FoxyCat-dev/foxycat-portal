//! Wayland client screenshot capture via `zwlr_screencopy_manager_v1`
//! (`SPEC-PORTAL-001` FR-PORTAL-013, `SPEC-WM-001` FR-WM-025).
//!
//! The capture runs on a fresh Wayland connection so it is independent from
//! the iced overlay connection. The UI closes and destroys its overlay surfaces
//! before requesting capture, so the compositor's composited frame no longer
//! contains the FoxyCat chooser or selection overlay.

use std::fmt;

use smithay_client_toolkit::{
    delegate_dispatch2, delegate_registry,
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputInfo, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shm::{Shm, ShmHandler, raw::RawPool},
};
use wayland_client::{
    Connection, Proxy, QueueHandle, WEnum,
    globals::{GlobalList, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_shm},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};

use crate::geometry::{Rect, Transform, logical_rect_to_buffer_rect};

/// Output metadata used to identify the target output on the capture
/// connection (where wl_registry global ids may differ from the UI connection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputTarget {
    pub name: Option<String>,
    pub description: Option<String>,
    pub logical_position: (i32, i32),
    pub logical_size: (i32, i32),
    pub scale_factor: i32,
    pub transform: Transform,
    pub model: String,
    pub make: String,
}

/// Requested capture target and optional logical region. `None` captures the
/// complete output framebuffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    pub target: OutputTarget,
    pub region: Option<Rect>,
}

/// Decoded screenshot pixels ready for PNG encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub enum CaptureError {
    Wayland(String),
    MissingOutput(String),
    Protocol(String),
    InvalidFrame(String),
    FrameFailed,
    Image(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wayland(message) => write!(f, "Wayland capture connection failed: {message}"),
            Self::MissingOutput(message) => {
                write!(f, "screenshot target output unavailable: {message}")
            }
            Self::Protocol(message) => write!(f, "screencopy protocol failed: {message}"),
            Self::InvalidFrame(message) => write!(f, "invalid screencopy frame: {message}"),
            Self::FrameFailed => write!(f, "compositor failed the screencopy frame"),
            Self::Image(message) => write!(f, "failed to decode captured pixels: {message}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Resolves the logical size advertised by an output, falling back to the
/// current mode divided by scale and rotated by transform when xdg-output is
/// not available.
pub fn output_logical_size(info: &OutputInfo) -> Option<(i32, i32)> {
    if let Some((width, height)) = info.logical_size
        && width > 0
        && height > 0
    {
        return Some((width, height));
    }
    let mode = info.modes.iter().find(|mode| mode.current)?;
    let scale = info.scale_factor.max(1);
    let (width, height) = (mode.dimensions.0 / scale, mode.dimensions.1 / scale);
    if width <= 0 || height <= 0 {
        return None;
    }
    let transform = transform_from_wl(info.transform);
    Some(transform.transform_size(width, height))
}

/// Fallback logical position from xdg-output or wl_output geometry.
pub fn output_logical_position(info: &OutputInfo) -> (i32, i32) {
    info.logical_position.unwrap_or(info.location)
}

/// Converts the wayland-client enum to our comparable transform token.
pub fn transform_from_wl(transform: wl_output::Transform) -> Transform {
    Transform::from_wl_code(u32::from(transform)).unwrap_or(Transform::Normal)
}

fn target_from_info(info: &OutputInfo) -> Option<OutputTarget> {
    let logical_size = output_logical_size(info)?;
    Some(OutputTarget {
        name: info.name.clone(),
        description: info.description.clone(),
        logical_position: output_logical_position(info),
        logical_size,
        scale_factor: info.scale_factor.max(1),
        transform: transform_from_wl(info.transform),
        model: info.model.clone(),
        make: info.make.clone(),
    })
}

/// Chooses the capture output matching the UI target descriptor. Connector
/// name is preferred when both sides advertise one; otherwise logical
/// geometry/scale/transform and make/model are compared.
fn select_output(
    outputs: &[(wl_output::WlOutput, OutputInfo)],
    target: &OutputTarget,
) -> Option<(wl_output::WlOutput, OutputInfo)> {
    if let Some(name) = &target.name
        && let Some(found) = outputs.iter().find(|(_, info)| {
            info.name.as_deref() == Some(name.as_str()) && output_logical_size(info).is_some()
        })
    {
        return Some(found.clone());
    }

    let mut best: Option<(u8, &(wl_output::WlOutput, OutputInfo))> = None;
    for candidate in outputs {
        let Some(candidate_target) = target_from_info(&candidate.1) else {
            continue;
        };
        let mut score = 0u8;
        if candidate_target.logical_position == target.logical_position
            && candidate_target.logical_size == target.logical_size
            && candidate_target.transform == target.transform
            && candidate_target.scale_factor == target.scale_factor
        {
            score += 4;
        }
        if target.description.is_some() && candidate_target.description == target.description {
            score += 2;
        }
        if candidate_target.model == target.model && candidate_target.make == target.make {
            score += 1;
        }
        if score > 0 && best.is_none_or(|(current, _)| score > current) {
            best = Some((score, candidate));
        }
    }
    best.map(|(_, candidate)| candidate.clone())
}

/// Captures one output through `zwlr_screencopy_manager_v1`, waits for the
/// compositor frame, and returns the cropped RGBA image.
pub fn capture_screenshot(request: &CaptureRequest) -> Result<CapturedImage, CaptureError> {
    let conn = Connection::connect_to_env()
        .map_err(|error| CaptureError::Wayland(format!("connect_to_env: {error}")))?;
    let (globals, mut event_queue) = registry_queue_init::<CaptureState>(&conn)
        .map_err(|error| CaptureError::Wayland(format!("registry_queue_init: {error}")))?;
    let qh = event_queue.handle();

    let registry_state = RegistryState::new(&globals);
    let output_state = OutputState::new(&globals, &qh);
    let shm = Shm::bind(&globals, &qh)
        .map_err(|error| CaptureError::Protocol(format!("wl_shm unavailable: {error}")))?;
    let manager = bind_manager(&globals, &qh)?;
    let manager_version = manager.version();

    let mut state = CaptureState {
        registry_state,
        output_state,
        shm,
        frame_buffer: None,
        buffer_done: false,
        frame_ready: false,
        frame_failed: false,
    };

    event_queue
        .roundtrip(&mut state)
        .map_err(|error| CaptureError::Wayland(format!("initial roundtrip: {error}")))?;
    event_queue
        .roundtrip(&mut state)
        .map_err(|error| CaptureError::Wayland(format!("output roundtrip: {error}")))?;

    let outputs: Vec<(wl_output::WlOutput, OutputInfo)> = state
        .output_state
        .outputs()
        .filter_map(|output| state.output_state.info(&output).map(|info| (output, info)))
        .collect();
    let (output, output_info) = select_output(&outputs, &request.target).ok_or_else(|| {
        let name = request.target.name.as_deref().unwrap_or("(unnamed)");
        CaptureError::MissingOutput(format!(
            "no output matches {name} at {:?} size {:?}",
            request.target.logical_position, request.target.logical_size
        ))
    })?;
    let logical_size = output_logical_size(&output_info).ok_or_else(|| {
        CaptureError::InvalidFrame("target output has no usable logical size".to_owned())
    })?;
    let transform = transform_from_wl(output_info.transform);

    let frame = manager.capture_output(0, &output, &qh, FrameData);
    loop {
        event_queue
            .roundtrip(&mut state)
            .map_err(|error| CaptureError::Wayland(format!("frame roundtrip: {error}")))?;
        if state.frame_failed {
            frame.destroy();
            return Err(CaptureError::FrameFailed);
        }
        if state.frame_buffer.is_some() && (manager_version < 3 || state.buffer_done) {
            break;
        }
    }
    let buffer_info = match state.frame_buffer {
        Some(buffer) => buffer,
        None => {
            frame.destroy();
            return Err(CaptureError::FrameFailed);
        }
    };
    if buffer_info.width == 0 || buffer_info.height == 0 {
        frame.destroy();
        return Err(CaptureError::InvalidFrame(
            "screencopy frame has zero dimensions".to_owned(),
        ));
    }
    let min_stride = buffer_info
        .width
        .checked_mul(4)
        .ok_or_else(|| CaptureError::InvalidFrame("frame stride overflow".to_owned()))?;
    if buffer_info.stride < min_stride {
        frame.destroy();
        return Err(CaptureError::InvalidFrame(format!(
            "frame stride {} is smaller than width {} * 4",
            buffer_info.stride, buffer_info.width
        )));
    }
    let buffer_size = (buffer_info.stride as usize)
        .checked_mul(buffer_info.height as usize)
        .ok_or_else(|| CaptureError::InvalidFrame("frame size overflow".to_owned()))?;
    if i32::try_from(buffer_size).is_err() {
        return Err(CaptureError::InvalidFrame(
            "frame too large for wl_shm".to_owned(),
        ));
    }
    let mut pool = RawPool::new(buffer_size, &state.shm)
        .map_err(|error| CaptureError::Image(format!("failed to create shm pool: {error}")))?;
    let buffer = pool.create_buffer(
        0,
        buffer_info.width as i32,
        buffer_info.height as i32,
        buffer_info.stride as i32,
        wl_shm::Format::Argb8888,
        BufferData,
        &qh,
    );
    frame.copy(&buffer);
    loop {
        event_queue
            .roundtrip(&mut state)
            .map_err(|error| CaptureError::Wayland(format!("copy roundtrip: {error}")))?;
        if state.frame_failed {
            frame.destroy();
            buffer.destroy();
            return Err(CaptureError::FrameFailed);
        }
        if state.frame_ready {
            break;
        }
    }

    let full_width = buffer_info.width;
    let full_height = buffer_info.height;
    let crop = match request.region {
        None => Rect::new(0, 0, full_width as i32, full_height as i32),
        Some(region) => logical_rect_to_buffer_rect(
            region,
            logical_size,
            (full_width as i32, full_height as i32),
            transform,
        )
        .ok_or_else(|| {
            CaptureError::InvalidFrame("selected region does not map to the output".to_owned())
        })?,
    };
    let rgba = crop_argb_to_rgba(
        pool.mmap(),
        buffer_info.stride as usize,
        full_width,
        full_height,
        crop,
    )?;
    frame.destroy();
    buffer.destroy();
    let _ = conn.flush();
    Ok(CapturedImage {
        width: crop.width as u32,
        height: crop.height as u32,
        rgba,
    })
}

fn bind_manager(
    globals: &GlobalList,
    qh: &QueueHandle<CaptureState>,
) -> Result<ZwlrScreencopyManagerV1, CaptureError> {
    globals
        .bind::<ZwlrScreencopyManagerV1, _, _>(qh, 1..=3, ManagerData)
        .map_err(|error| {
            CaptureError::Protocol(format!("zwlr_screencopy_manager_v1 unavailable: {error}"))
        })
}

/// Capture state for sctk output/shm dispatch and screencopy frame events.
struct CaptureState {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    frame_buffer: Option<FrameBuffer>,
    buffer_done: bool,
    frame_ready: bool,
    frame_failed: bool,
}

#[derive(Debug, Clone, Copy)]
struct FrameBuffer {
    width: u32,
    height: u32,
    stride: u32,
}

impl OutputHandler for CaptureState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl ProvidesRegistryState for CaptureState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState];
}

impl ShmHandler for CaptureState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

#[derive(Debug)]
struct ManagerData;

#[derive(Debug)]
struct FrameData;

#[derive(Debug)]
struct BufferData;

impl Dispatch2<ZwlrScreencopyManagerV1, CaptureState> for ManagerData {
    fn event(
        &self,
        _state: &mut CaptureState,
        _proxy: &ZwlrScreencopyManagerV1,
        _event: zwlr_screencopy_manager_v1::Event,
        _conn: &Connection,
        _qh: &QueueHandle<CaptureState>,
    ) {
    }
}

impl Dispatch2<ZwlrScreencopyFrameV1, CaptureState> for FrameData {
    fn event(
        &self,
        state: &mut CaptureState,
        _proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _conn: &Connection,
        _qh: &QueueHandle<CaptureState>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let format = match format {
                    WEnum::Value(format) => format,
                    WEnum::Unknown(_) => {
                        state.frame_failed = true;
                        return;
                    }
                };
                if format != wl_shm::Format::Argb8888 {
                    state.frame_failed = true;
                    state.frame_buffer = None;
                    return;
                }
                state.frame_buffer = Some(FrameBuffer {
                    width,
                    height,
                    stride,
                });
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.frame_ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.frame_failed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch2<wl_buffer::WlBuffer, CaptureState> for BufferData {
    fn event(
        &self,
        _state: &mut CaptureState,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _conn: &Connection,
        _qh: &QueueHandle<CaptureState>,
    ) {
    }
}

delegate_registry!(CaptureState);
delegate_dispatch2!(CaptureState);

/// Copies a sub-rectangle out of an ARGB8888 `wl_shm` buffer into tightly
/// packed RGBA bytes.
pub fn crop_argb_to_rgba(
    pixels: &[u8],
    stride: usize,
    full_width: u32,
    full_height: u32,
    crop: Rect,
) -> Result<Vec<u8>, CaptureError> {
    if full_width == 0 || full_height == 0 || crop.width <= 0 || crop.height <= 0 {
        return Err(CaptureError::Image("empty capture rectangle".to_owned()));
    }
    let crop_x =
        usize::try_from(crop.x).map_err(|_| CaptureError::Image("negative crop x".to_owned()))?;
    let crop_y =
        usize::try_from(crop.y).map_err(|_| CaptureError::Image("negative crop y".to_owned()))?;
    let crop_w = usize::try_from(crop.width)
        .map_err(|_| CaptureError::Image("negative crop width".to_owned()))?;
    let crop_h = usize::try_from(crop.height)
        .map_err(|_| CaptureError::Image("negative crop height".to_owned()))?;
    let full_w = full_width as usize;
    let full_h = full_height as usize;
    if stride
        < full_w
            .checked_mul(4)
            .ok_or_else(|| CaptureError::Image("frame width overflow".to_owned()))?
    {
        return Err(CaptureError::Image(format!(
            "frame stride {stride} is smaller than width {full_width} * 4"
        )));
    }
    let required = stride
        .checked_mul(full_h)
        .ok_or_else(|| CaptureError::Image("frame size overflow".to_owned()))?;
    if pixels.len() < required {
        return Err(CaptureError::Image(format!(
            "frame buffer is {} bytes, expected at least {required}",
            pixels.len()
        )));
    }
    if crop_x
        .checked_add(crop_w)
        .is_none_or(|right| right > full_w)
        || crop_y
            .checked_add(crop_h)
            .is_none_or(|bottom| bottom > full_h)
    {
        return Err(CaptureError::Image(
            "crop rectangle exceeds the captured frame".to_owned(),
        ));
    }
    let capacity = crop_w
        .checked_mul(crop_h)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| CaptureError::Image("output image size overflow".to_owned()))?;
    let mut rgba = Vec::with_capacity(capacity);
    for row in 0..crop_h {
        let source_row = (crop_y + row) * stride + crop_x * 4;
        for column in 0..crop_w {
            let offset = source_row + column * 4;
            let blue = pixels[offset];
            let green = pixels[offset + 1];
            let red = pixels[offset + 2];
            let alpha = pixels[offset + 3];
            rgba.extend_from_slice(&[red, green, blue, alpha]);
        }
    }
    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-PORTAL-013 — ARGB8888 shm rows are converted to packed RGBA
    /// and cropped honoring stride padding.
    #[test]
    fn crops_argb_frame_to_rgba() {
        // 3x2 frame, stride 16 (one padding pixel per row).
        // Little-endian ARGB8888 memory bytes are B, G, R, A.
        let mut pixels = vec![0u8; 16 * 2];
        let mut set = |x: usize, y: usize, b: u8, g: u8, r: u8, a: u8| {
            let offset = y * 16 + x * 4;
            pixels[offset..offset + 4].copy_from_slice(&[b, g, r, a]);
        };
        set(0, 0, 1, 2, 3, 4);
        set(1, 0, 11, 12, 13, 14);
        set(2, 0, 21, 22, 23, 24);
        set(0, 1, 31, 32, 33, 34);
        set(1, 1, 41, 42, 43, 44);
        set(2, 1, 51, 52, 53, 54);

        let cropped = crop_argb_to_rgba(&pixels, 16, 3, 2, Rect::new(1, 0, 2, 2)).unwrap();
        assert_eq!(
            cropped,
            vec![
                13, 12, 11, 14, 23, 22, 21, 24, 43, 42, 41, 44, 53, 52, 51, 54
            ]
        );
        assert!(crop_argb_to_rgba(&pixels, 16, 3, 2, Rect::new(2, 0, 2, 1)).is_err());
        assert!(crop_argb_to_rgba(&pixels, 16, 3, 2, Rect::new(0, 0, 0, 1)).is_err());
        assert!(crop_argb_to_rgba(&pixels[..10], 16, 3, 2, Rect::new(0, 0, 1, 1)).is_err());
    }

    /// REQ: FR-PORTAL-013 — all wl_output transforms map to comparable tokens.
    #[test]
    fn transforms_map_from_wl_values() {
        assert_eq!(
            transform_from_wl(wl_output::Transform::Normal),
            Transform::Normal
        );
        assert_eq!(
            transform_from_wl(wl_output::Transform::_90),
            Transform::Rotate90
        );
        assert_eq!(
            transform_from_wl(wl_output::Transform::_180),
            Transform::Rotate180
        );
        assert_eq!(
            transform_from_wl(wl_output::Transform::_270),
            Transform::Rotate270
        );
        assert_eq!(
            transform_from_wl(wl_output::Transform::Flipped),
            Transform::Flipped
        );
        assert_eq!(
            transform_from_wl(wl_output::Transform::Flipped90),
            Transform::Flipped90
        );
        assert_eq!(
            transform_from_wl(wl_output::Transform::Flipped180),
            Transform::Flipped180
        );
        assert_eq!(
            transform_from_wl(wl_output::Transform::Flipped270),
            Transform::Flipped270
        );
    }
}
