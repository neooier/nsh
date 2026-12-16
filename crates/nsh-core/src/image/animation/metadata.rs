//! Output geometry and the legacy GIF/WebP delay policy.
use image::RgbaImage;

/// How a codec positions its next read, independent of whether the
/// container knows all frame delays up front.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AccessMode {
    Sequential,
    Indexed,
}

/// Known immediately after opening. A sequential codec can discover the
/// canvas, delays and frame count as it reads.
#[derive(Clone, Copy)]
pub(super) struct Metadata {
    pub(super) plays: u32,
    pub(super) access: AccessMode,
}

/// A complete, composited frame with the codec's delay policy applied.
pub(super) struct Frame {
    pub(super) pixels: RgbaImage,
    pub(super) delay_ms: u32,
}

/// The longest side a frame decodes at.
pub(super) const MAX_DIMENSION: u32 = 8192;

/// A frame's delay in ms: as browsers and iOS, delays under 20ms (often
/// written as 0 by tools that meant "fast") show for 100ms.
pub fn frame_delay(delay: image::Delay) -> u32 {
    let (numer, denom) = delay.numer_denom_ms();
    match numer / denom.max(1) {
        ms if ms >= 20 => ms,
        _ => 100,
    }
}

/// `size` with its longest side at most `longest` (0: its own) and
/// [`MAX_DIMENSION`], never enlarged.
pub fn scaled(size: (u32, u32), longest: u32) -> (u32, u32) {
    let (w, h) = size;
    let side = w.max(h);
    let limit = match longest {
        0 => MAX_DIMENSION,
        l => l.min(MAX_DIMENSION),
    };
    if side <= limit {
        return size;
    }
    let f = limit as f64 / side as f64;
    (
        ((w as f64 * f).round() as u32).max(1),
        ((h as f64 * f).round() as u32).max(1),
    )
}

/// `rgba` at [`scaled`] size.
pub fn shrunk(rgba: RgbaImage, longest: u32) -> RgbaImage {
    let size = rgba.dimensions();
    match scaled(size, longest) {
        s if s == size => rgba,
        (w, h) => image::imageops::thumbnail(&rgba, w, h),
    }
}
