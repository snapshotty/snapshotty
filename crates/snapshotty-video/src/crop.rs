//! Frame crop geometry: normalized crop rectangles, handle dragging with optional aspect lock,
//! even-pixel conversion for H.264, and projection of zoom focus data into the cropped frame.

use snapshotty_core::{Point, Rect, Size};
use snapshotty_db::{MouseSample, RecordingCoordinateSpace, RecordingMetadata};

use crate::zoom_autofocus::ZoomSegment;

/// Crop rectangle as whole, even source pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropPixels {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Part of the crop rectangle being dragged: `-1` / `1` is the left/right (top/bottom) edge and
/// `0` leaves that axis alone. Both axes at `0` move the whole rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropHandle {
    pub x: i8,
    pub y: i8,
}

impl CropHandle {
    pub const MOVE: Self = Self { x: 0, y: 0 };

    pub fn new(x: i8, y: i8) -> Self {
        Self { x, y }
    }
}

/// Crop math in normalized (`0..=1`, top-left origin) frame coordinates.
pub struct VideoCrop;

impl VideoCrop {
    /// Smallest crop side in source pixels (or the whole side of a smaller source).
    pub const MIN_PIXELS: f64 = 32.0;

    pub const FULL: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    pub fn is_finite(rect: Rect) -> bool {
        [rect.x, rect.y, rect.width, rect.height]
            .iter()
            .all(|v| v.is_finite())
    }

    fn min_size(natural: Size) -> (f64, f64) {
        (
            (Self::MIN_PIXELS / natural.width.max(1.0)).min(1.0),
            (Self::MIN_PIXELS / natural.height.max(1.0)).min(1.0),
        )
    }

    /// Moves/grows `rect` so it lies inside the frame and respects [`Self::MIN_PIXELS`].
    pub fn clamped(rect: Rect, natural: Size) -> Rect {
        let (min_w, min_h) = Self::min_size(natural);
        let r = rect.standardized();
        let (x0, x1) = (r.min_x().clamp(0.0, 1.0), r.max_x().clamp(0.0, 1.0));
        let (y0, y1) = (r.min_y().clamp(0.0, 1.0), r.max_y().clamp(0.0, 1.0));
        let w = (x1 - x0).clamp(min_w, 1.0);
        let h = (y1 - y0).clamp(min_h, 1.0);
        Rect::new(x0.min(1.0 - w), y0.min(1.0 - h), w, h)
    }

    /// Clamped crop, or `None` when it covers the whole frame (or is not a number).
    pub fn normalized(rect: Rect, natural: Size) -> Option<Rect> {
        if !Self::is_finite(rect) {
            return None;
        }
        let r = Self::clamped(rect, natural);
        let (fw, fh) = (even_floor(natural.width), even_floor(natural.height));
        let px = Self::pixels(r, fw, fh);
        (px.width < fw || px.height < fh).then_some(r)
    }

    /// Even-aligned pixel rectangle of `crop` inside a `frame_w × frame_h` frame.
    pub fn pixels(crop: Rect, frame_w: u32, frame_h: u32) -> CropPixels {
        let axis = |start: f64, end: f64, len: u32| -> (u32, u32) {
            let len = (len - len % 2).max(2);
            let even = |v: f64| ((v * f64::from(len) / 2.0).round().max(0.0) as u32 * 2).min(len);
            let lo = even(start).min(len - 2);
            let hi = even(end).max(lo + 2);
            (lo, hi - lo)
        };
        let (x, width) = axis(crop.min_x(), crop.max_x(), frame_w);
        let (y, height) = axis(crop.min_y(), crop.max_y(), frame_h);
        CropPixels {
            x,
            y,
            width,
            height,
        }
    }

    /// Largest rectangle of the given pixel aspect ratio, centered on `rect` where possible.
    pub fn with_aspect(rect: Rect, aspect: f64, natural: Size) -> Rect {
        let k = Self::normalized_ratio(aspect, natural);
        let w = k.min(1.0);
        let h = (w / k).min(1.0);
        let c = rect.center();
        Rect::new(
            (c.x - w * 0.5).clamp(0.0, 1.0 - w),
            (c.y - h * 0.5).clamp(0.0, 1.0 - h),
            w,
            h,
        )
    }

    /// Pixel aspect ratio expressed as normalized width / normalized height.
    fn normalized_ratio(aspect: f64, natural: Size) -> f64 {
        (aspect * natural.height.max(1.0) / natural.width.max(1.0)).max(1e-6)
    }

    /// Result of dragging `handle` of `start` by a normalized delta, optionally locked to a pixel
    /// aspect ratio. The opposite edge or corner stays put and the result stays in the frame.
    pub fn drag(
        start: Rect,
        handle: CropHandle,
        dx: f64,
        dy: f64,
        aspect: Option<f64>,
        natural: Size,
    ) -> Rect {
        if handle == CropHandle::MOVE {
            return Rect::new(
                (start.x + dx).clamp(0.0, (1.0 - start.width).max(0.0)),
                (start.y + dy).clamp(0.0, (1.0 - start.height).max(0.0)),
                start.width,
                start.height,
            );
        }
        let (min_w, min_h) = Self::min_size(natural);
        let Some(aspect) = aspect else {
            let axis = |lo: f64, hi: f64, dir: i8, d: f64, min: f64| -> (f64, f64) {
                match dir {
                    -1 => ((lo + d).clamp(0.0, (hi - min).max(0.0)), hi),
                    1 => (lo, (hi + d).clamp((lo + min).min(1.0), 1.0)),
                    _ => (lo, hi),
                }
            };
            let (x0, x1) = axis(start.min_x(), start.max_x(), handle.x, dx, min_w);
            let (y0, y1) = axis(start.min_y(), start.max_y(), handle.y, dy, min_h);
            return Self::clamped(Rect::new(x0, y0, x1 - x0, y1 - y0), natural);
        };

        let k = Self::normalized_ratio(aspect, natural);
        let want_w = start.width + dx * f64::from(handle.x);
        let want_h = start.height + dy * f64::from(handle.y);
        let want = match (handle.x, handle.y) {
            (0, _) => want_h * k,
            (_, 0) => want_w,
            _ => want_w.max(want_h * k),
        };
        let c = start.center();
        let room = |dir: i8, lo: f64, hi: f64, mid: f64| match dir {
            -1 => hi,
            1 => 1.0 - lo,
            _ => 2.0 * mid.min(1.0 - mid),
        };
        let room_w = room(handle.x, start.min_x(), start.max_x(), c.x);
        let room_h = room(handle.y, start.min_y(), start.max_y(), c.y);
        let w = want.max(min_w.max(min_h * k)).min(room_w.min(room_h * k));
        let h = w / k;
        let origin = |dir: i8, lo: f64, hi: f64, mid: f64, len: f64| match dir {
            -1 => hi - len,
            1 => lo,
            _ => mid - len * 0.5,
        };
        Rect::new(
            origin(handle.x, start.min_x(), start.max_x(), c.x, w),
            origin(handle.y, start.min_y(), start.max_y(), c.y, h),
            w,
            h,
        )
    }

    /// Full-frame point expressed in the cropped frame (clamped to its edges).
    pub fn map_point(p: Point, crop: Rect) -> Point {
        Point::new(
            (p.x - crop.x) / crop.width.max(1e-6),
            (p.y - crop.y) / crop.height.max(1e-6),
        )
        .clamped_unit()
    }

    /// Zoom segment whose focus points are expressed in the cropped frame.
    pub fn map_zoom(segment: &ZoomSegment, crop: Rect) -> ZoomSegment {
        let mut out = segment.clone();
        out.zoom_center = Self::map_point(out.zoom_center, crop);
        for key in out.smart_keyframes.iter_mut().flatten() {
            key.center = Self::map_point(key.center, crop);
        }
        out
    }

    /// Recording metadata whose mouse samples are expressed in the cropped frame, so follow-mouse
    /// zooms are planned inside it. Samples outside the crop count as outside the capture.
    pub fn map_mouse_metadata(meta: &RecordingMetadata, crop: Rect) -> RecordingMetadata {
        let mut out = meta.clone();
        out.coordinate_space = RecordingCoordinateSpace::TopLeftNormalized;
        for s in &mut out.mouse_samples {
            let y = match meta.coordinate_space {
                RecordingCoordinateSpace::TopLeftNormalized => s.normalized_y,
                RecordingCoordinateSpace::BottomLeftNormalized => 1.0 - s.normalized_y,
            };
            let p = Point::new(s.normalized_x, y);
            let q = Self::map_point(p, crop);
            *s = MouseSample {
                time: s.time,
                normalized_x: q.x,
                normalized_y: q.y,
                is_inside_capture: s.is_inside_capture && crop.contains_point(p),
            };
        }
        out
    }
}

fn even_floor(v: f64) -> u32 {
    let v = v.round().max(2.0) as u32;
    v - v % 2
}
