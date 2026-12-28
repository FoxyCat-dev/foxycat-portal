//! Output transform and screenshot crop geometry (`SPEC-PORTAL-001`
//! FR-PORTAL-013).
//!
//! Selection coordinates are logical pixels local to one output. The
//! screencopy buffer is the output's full physical framebuffer (WL_OUTPUT mode
//! size). Mapping from logical selection to framebuffer rectangle honors the
//! output scale and rotation/flip transform in the same way as FoxyCat WM's
//! `zwlr_screencopy_manager_v1` region mapping (`SPEC-WM-001` FR-WM-025).

/// Integer rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    /// Normalizes two corner points and clamps them to `(width, height)`.
    pub fn from_drag(
        start: (f32, f32),
        end: (f32, f32),
        logical_width: i32,
        logical_height: i32,
    ) -> Self {
        let max_x = f64::from(logical_width.max(0));
        let max_y = f64::from(logical_height.max(0));
        let clamp_x = |value: f32| -> i64 {
            let value = f64::from(value);
            if !value.is_finite() {
                return 0;
            }
            value.round().clamp(0.0, max_x) as i64
        };
        let clamp_y = |value: f32| -> i64 {
            let value = f64::from(value);
            if !value.is_finite() {
                return 0;
            }
            value.round().clamp(0.0, max_y) as i64
        };
        let x1 = clamp_x(start.0);
        let y1 = clamp_y(start.1);
        let x2 = clamp_x(end.0);
        let y2 = clamp_y(end.1);
        let left = x1.min(x2);
        let top = y1.min(y2);
        let right = x1.max(x2);
        let bottom = y1.max(y2);
        Self {
            x: left as i32,
            y: top as i32,
            width: (right - left) as i32,
            height: (bottom - top) as i32,
        }
    }
}

/// Wayland output transform values (`wl_output.transform`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Transform {
    #[default]
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

impl Transform {
    /// Converts the raw Wayland protocol enum value to our transform.
    pub fn from_wl_code(code: u32) -> Option<Self> {
        Some(match code {
            0 => Self::Normal,
            1 => Self::Rotate90,
            2 => Self::Rotate180,
            3 => Self::Rotate270,
            4 => Self::Flipped,
            5 => Self::Flipped90,
            6 => Self::Flipped180,
            7 => Self::Flipped270,
            _ => return None,
        })
    }

    pub fn swaps_axes(self) -> bool {
        matches!(
            self,
            Self::Rotate90 | Self::Rotate270 | Self::Flipped90 | Self::Flipped270
        )
    }

    pub fn invert(self) -> Self {
        match self {
            Self::Normal => Self::Normal,
            Self::Flipped => Self::Flipped,
            Self::Rotate90 => Self::Rotate270,
            Self::Rotate180 => Self::Rotate180,
            Self::Rotate270 => Self::Rotate90,
            Self::Flipped90 => Self::Flipped270,
            Self::Flipped180 => Self::Flipped180,
            Self::Flipped270 => Self::Flipped90,
        }
    }

    pub fn transform_size(self, width: i32, height: i32) -> (i32, i32) {
        if self.swaps_axes() {
            (height, width)
        } else {
            (width, height)
        }
    }

    /// Applies this transform to a rectangle inside an area of `area_width` x
    /// `area_height`.
    pub fn transform_rect_in(self, rect: Rect, area_width: i32, area_height: i32) -> Rect {
        let (width, height) = self.transform_size(rect.width, rect.height);
        let (x, y) = match self {
            Self::Normal => (rect.x, rect.y),
            Self::Rotate90 => (area_height - rect.y - rect.height, rect.x),
            Self::Rotate180 => (
                area_width - rect.x - rect.width,
                area_height - rect.y - rect.height,
            ),
            Self::Rotate270 => (rect.y, area_width - rect.x - rect.width),
            Self::Flipped => (area_width - rect.x - rect.width, rect.y),
            Self::Flipped90 => (
                area_height - rect.y - rect.height,
                area_width - rect.x - rect.width,
            ),
            Self::Flipped180 => (rect.x, area_height - rect.y - rect.height),
            Self::Flipped270 => (rect.y, rect.x),
        };
        Rect::new(x, y, width, height)
    }
}

/// Maps a logical selection rectangle on one output to a crop rectangle in
/// the full physical output framebuffer.
///
/// `selection` is clipped to the output logical size. The result is clipped to
/// the physical framebuffer. Returns `None` for empty selections or invalid
/// sizes.
pub fn logical_rect_to_buffer_rect(
    selection: Rect,
    logical_size: (i32, i32),
    physical_size: (i32, i32),
    transform: Transform,
) -> Option<Rect> {
    let (logical_w, logical_h) = logical_size;
    let (physical_w, physical_h) = physical_size;
    if logical_w <= 0 || logical_h <= 0 || physical_w <= 0 || physical_h <= 0 {
        return None;
    }
    let x1 = i64::from(selection.x).max(0);
    let y1 = i64::from(selection.y).max(0);
    let x2 = (i64::from(selection.x) + i64::from(selection.width)).min(i64::from(logical_w));
    let y2 = (i64::from(selection.y) + i64::from(selection.height)).min(i64::from(logical_h));
    if x2 <= x1 || y2 <= y1 {
        return None;
    }

    // Physical geometry in the output's logical orientation (unswapped
    // framebuffer dimensions).
    let (orientation_w, orientation_h) = transform.transform_size(physical_w, physical_h);
    let scale_x = f64::from(orientation_w) / f64::from(logical_w);
    let scale_y = f64::from(orientation_h) / f64::from(logical_h);
    let scaled_x = (x1 as f64 * scale_x).round() as i32;
    let scaled_y = (y1 as f64 * scale_y).round() as i32;
    let scaled_w = (((x2 - x1) as f64 * scale_x).round() as i32).max(1);
    let scaled_h = (((y2 - y1) as f64 * scale_y).round() as i32).max(1);
    let scaled = Rect::new(scaled_x, scaled_y, scaled_w, scaled_h);

    // The framebuffer is stored in the inverse transform's orientation.
    let (coord_w, coord_h) = transform.transform_size(physical_w, physical_h);
    let mapped = transform
        .invert()
        .transform_rect_in(scaled, coord_w, coord_h);

    let left = mapped.x.max(0);
    let top = mapped.y.max(0);
    let right = (i64::from(mapped.x) + i64::from(mapped.width)).min(i64::from(physical_w));
    let bottom = (i64::from(mapped.y) + i64::from(mapped.height)).min(i64::from(physical_h));
    if right <= i64::from(left) || bottom <= i64::from(top) {
        return None;
    }
    Some(Rect::new(
        left,
        top,
        (right - i64::from(left)) as i32,
        (bottom - i64::from(top)) as i32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FR-PORTAL-013 — logical drag normalization clamps corners to the
    /// output bounds on either drag direction.
    #[test]
    fn drag_rect_is_normalized_and_clamped() {
        assert_eq!(
            Rect::from_drag((100.4, 50.2), (20.0, 80.9), 200, 100),
            Rect::new(20, 50, 80, 31)
        );
        assert_eq!(
            Rect::from_drag((-50.0, -10.0), (500.0, 300.0), 200, 100),
            Rect::new(0, 0, 200, 100)
        );
        assert_eq!(
            Rect::from_drag((40.0, 40.0), (40.0, 40.0), 200, 100),
            Rect::new(40, 40, 0, 0)
        );
        assert!(Rect::from_drag((10.0, 10.0), (10.0, 50.0), 200, 100).is_empty());
    }

    /// REQ: FR-PORTAL-013 — full logical regions map to the complete output
    /// framebuffer, accounting for rotation and scale.
    #[test]
    fn maps_full_rect_for_scale_and_rotation() {
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(0, 0, 1280, 700),
                (1280, 700),
                (1280, 700),
                Transform::Normal
            ),
            Some(Rect::new(0, 0, 1280, 700))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(0, 0, 640, 350),
                (640, 350),
                (1280, 700),
                Transform::Normal
            ),
            Some(Rect::new(0, 0, 1280, 700))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(0, 0, 700, 1280),
                (700, 1280),
                (1280, 700),
                Transform::Rotate90
            ),
            Some(Rect::new(0, 0, 1280, 700))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(0, 0, 1280, 700),
                (1280, 700),
                (1280, 700),
                Transform::Flipped180
            ),
            Some(Rect::new(0, 0, 1280, 700))
        );
    }

    /// REQ: FR-PORTAL-013 — arbitrary area selection maps through rotation,
    /// flip, and scale matching FR-WM-025 region semantics.
    #[test]
    fn maps_selection_through_transform_and_scale() {
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(100, 50, 30, 40),
                (640, 350),
                (1280, 700),
                Transform::Normal
            ),
            Some(Rect::new(200, 100, 60, 80))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(10, 20, 30, 40),
                (700, 1280),
                (1280, 700),
                Transform::Rotate90
            ),
            Some(Rect::new(20, 660, 40, 30))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(10, 20, 30, 40),
                (700, 1280),
                (1280, 700),
                Transform::Flipped90
            ),
            Some(Rect::new(20, 10, 40, 30))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(10, 20, 30, 40),
                (700, 1280),
                (1280, 700),
                Transform::Flipped270
            ),
            Some(Rect::new(1220, 660, 40, 30))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(0, 0, 1000, 500),
                (640, 350),
                (1280, 700),
                Transform::Flipped180
            ),
            Some(Rect::new(0, 0, 1280, 700))
        );
    }

    /// REQ: FR-PORTAL-013 — selections are clipped to the output and empty or
    /// out-of-range selections are rejected.
    #[test]
    fn clips_and_rejects_empty_selections() {
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(-10, -10, 30, 30),
                (100, 100),
                (100, 100),
                Transform::Normal
            ),
            Some(Rect::new(0, 0, 20, 20))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(90, 90, 30, 30),
                (100, 100),
                (100, 100),
                Transform::Normal
            ),
            Some(Rect::new(90, 90, 10, 10))
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(200, 0, 10, 10),
                (100, 100),
                (100, 100),
                Transform::Normal
            ),
            None
        );
        assert_eq!(
            logical_rect_to_buffer_rect(
                Rect::new(0, 0, 0, 10),
                (100, 100),
                (100, 100),
                Transform::Normal
            ),
            None
        );
    }
}
