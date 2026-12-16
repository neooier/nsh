//! Shared stream limits and accounting for worker lifetimes.
use std::sync::Mutex;

use super::scaled;

/// Frames of an animated image decoded at most (as iOS; longer ones stop
/// at the last of them).
pub const MAX_FRAMES: usize = 600;

/// The most bytes one animation keeps decoded: larger ones stream.
pub const MAX_CACHED_BYTES: usize = 48 << 20;

/// The working memory every stream shares (each one's estimated by
/// [`working_bytes`]).
pub const MAX_STREAMING_BYTES: usize = 128 << 20;

/// Streams decoding at once.
pub const MAX_STREAMS: usize = 4;

/// Frames a stream decodes ahead of the one showing.
pub(super) const AHEAD: usize = 2;

/// The working memory a stream of an animation `natural` pixels large,
/// shown at `longest`, takes: the decoder's full-size canvases and the
/// frames it holds at the size shown. `None` when it exceeds
/// [`MAX_STREAMING_BYTES`]: such an animation never streams.
pub fn working_bytes(natural: (u32, u32), longest: u32) -> Option<usize> {
    let (w, h) = natural;
    let (tw, th) = scaled(natural, longest);
    let full = (w as usize).checked_mul(h as usize)?.checked_mul(12)?;
    let held = (tw as usize)
        .checked_mul(th as usize)?
        .checked_mul(4 * (AHEAD + 2))?;
    let bytes = full.checked_add(held)?;
    (bytes <= MAX_STREAMING_BYTES).then_some(bytes)
}

/// Working memory the running streams take, and how many run.
static USAGE: Mutex<(usize, usize)> = Mutex::new((0, 0));

/// Takes `bytes` of [`MAX_STREAMING_BYTES`] for a worker, if there is room.
pub(super) fn reserve(bytes: usize) -> bool {
    let mut usage = USAGE.lock().unwrap_or_else(|e| e.into_inner());
    if usage.1 >= MAX_STREAMS || usage.0 + bytes > MAX_STREAMING_BYTES {
        return false;
    }
    usage.0 += bytes;
    usage.1 += 1;
    true
}

pub(super) fn release(bytes: usize) {
    let mut usage = USAGE.lock().unwrap_or_else(|e| e.into_inner());
    usage.0 -= bytes;
    usage.1 -= 1;
}
