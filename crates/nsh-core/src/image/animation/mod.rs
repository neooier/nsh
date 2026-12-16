//! Animated GIF, WebP and optional AVIF for the backends that decode with the `image`
//! crate (Windows, Linux, GPUI; ImageIO and the system decoders play the
//! others). WebP needs the feature `animation`: with `animation-gif` alone
//! [`format`] tells no WebP, and image-webp is not linked.
//!
//! Indexed streams use the container timeline and decode on demand.
//! For GIF and WebP, [`decode`] reads every frame at the size the view shows it. An
//! animation whose frames fit [`MAX_CACHED_BYTES`] keeps them all decoded.
//! A larger one, such as a screen recording shown enlarged, keeps its
//! encoded bytes and streams: while it plays, a worker decodes its frames in
//! playing order, [`AHEAD`] ahead of the one showing, so it plays as sharp
//! as its view shows it rather than shrinking until every frame fits.
//! Streams share [`MAX_STREAMING_BYTES`] of working memory, at most
//! [`MAX_STREAMS`] at once: one that finds no room keeps its frame until
//! room frees. A stream asked for no frame for [`stream::IDLE`] (its view is no
//! longer drawn) ends and frees its room; drawing starts it again. An
//! animation too large to stream at all decodes as small as its frames fit
//! the cache.
//!
//! A backend gives [`decode`] the function that turns a frame's RGBA pixels
//! into what it draws (its texture), which runs on the decoding thread, and
//! asks [`Animation::frame`] for the frame its timeline shows.

use std::sync::Arc;

use image::{ImageFormat, RgbaImage};

mod budget;
mod codecs;
mod decoder;
#[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
mod indexed;
#[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
pub use indexed::Playback;
mod metadata;
mod stream;

use budget::AHEAD;
pub use budget::{MAX_CACHED_BYTES, MAX_FRAMES, MAX_STREAMING_BYTES, MAX_STREAMS, working_bytes};
pub use codecs::format;
use decoder::open;
pub use metadata::{frame_delay, scaled, shrunk};
use stream::{Source, Stream};

#[cfg(test)]
mod tests;

/// What [`decode`] read.
pub struct Decoded<F> {
    /// The first frame (what shows before it plays).
    pub first: F,
    /// Its own size in pixels.
    pub natural: (u32, u32),
    /// Its frames, when it has more than one.
    pub animation: Option<Animation<F>>,
}

/// The frames of an animated image.
pub struct Animation<F> {
    /// Each frame's delay in ms ([`frame_delay`]).
    pub delays: Vec<u32>,
    /// Plays before it stops on its last frame; 0: forever.
    pub plays: u32,
    frames: Store<F>,
}

enum Store<F> {
    Cached(Vec<F>),
    Streamed(Stream<F>),
    #[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
    Indexed(indexed::Indexed<F>),
}

impl<F: Clone + Send + 'static> Animation<F> {
    /// Its frames.
    pub fn len(&self) -> usize {
        self.delays.len()
    }

    /// True when it has no frames (never: [`decode`] makes none such).
    pub fn is_empty(&self) -> bool {
        self.delays.is_empty()
    }

    /// The frame to show at `index`: a streamed animation's once decoded,
    /// until then the one showing (which also asks its worker for the
    /// frames ahead).
    pub fn frame(&self, index: usize) -> F {
        match &self.frames {
            Store::Cached(frames) => frames[index.min(frames.len() - 1)].clone(),
            Store::Streamed(stream) => stream.frame(index % self.delays.len()),
            #[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
            Store::Indexed(indexed) => indexed.frame(index % self.delays.len()),
        }
    }

    /// The complete immutable frame array, empty for streams (including
    /// indexed sequences that fill individual slots during playback).
    pub fn cached(&self) -> &[F] {
        match &self.frames {
            Store::Cached(frames) => frames,
            _ => &[],
        }
    }

    /// True when its frames stream rather than stay decoded.
    pub fn streams(&self) -> bool {
        !matches!(self.frames, Store::Cached(_))
    }

    /// Frames it holds decoded at most (to count its memory).
    pub fn held_frames(&self) -> usize {
        match &self.frames {
            Store::Cached(frames) => frames.len(),
            Store::Streamed(_) => AHEAD + 2,
            #[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
            Store::Indexed(indexed) => indexed.held_frames(),
        }
    }

    /// Bytes it holds besides its decoded frames: a stream's encoded file
    /// and its decoder's working memory.
    pub fn other_bytes(&self) -> usize {
        match &self.frames {
            Store::Cached(_) => 0,
            Store::Streamed(stream) => stream.other_bytes(),
            #[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
            Store::Indexed(indexed) => indexed.other_bytes(),
        }
    }
}

/// Decodes the frames of a GIF, WebP or AVIF `bytes` ([`format`]), their longest
/// side at most `longest` pixels (0: their own), each made what the backend
/// draws by `convert`. `None` when it is a still WebP. `stream`: an
/// animation over [`MAX_CACHED_BYTES`] may stream ([`Animation::frame`]);
/// without it, it decodes as small as its frames fit.
pub fn decode<F: Clone + Send + 'static>(
    bytes: &[u8],
    format: ImageFormat,
    longest: u32,
    stream: bool,
    convert: fn(RgbaImage) -> F,
) -> Result<Option<Decoded<F>>, String> {
    #[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
    if format == ImageFormat::Avif {
        return codecs::avif::decode(bytes, longest, stream, convert).map(Some);
    }
    let Some(mut decoder) = open(bytes, format)? else {
        return Ok(None);
    };
    let (mut kept, mut delays, mut total) = (Vec::new(), Vec::new(), 0usize);
    let mut natural = None;
    let mut over = false;
    let plays = decoder.metadata().plays;
    for _ in 0..MAX_FRAMES {
        let frame = match decoder.next_frame() {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            // A damaged frame ends the animation; what decoded plays.
            Err(e) if !delays.is_empty() => {
                log::debug!("image: animation cut short: {e}");
                break;
            }
            Err(e) => return Err(e),
        };
        delays.push(frame.delay_ms);
        let buffer = frame.pixels;
        natural.get_or_insert(buffer.dimensions());
        let (w, h) = scaled(buffer.dimensions(), longest);
        total += w as usize * h as usize * 4;
        if total > MAX_CACHED_BYTES && !over {
            // Too large to keep: the rest are read for their delays.
            over = true;
            kept.truncate(1);
        }
        if !over || kept.is_empty() {
            kept.push(convert(shrunk(buffer, longest)));
        }
    }
    drop(decoder);
    let natural = natural.ok_or("no frames")?;
    let first = kept[0].clone();
    if delays.len() < 2 {
        return Ok(Some(Decoded {
            first,
            natural,
            animation: None,
        }));
    }
    let frames = if !over {
        Store::Cached(kept)
    } else if let Some(working) = working_bytes(natural, longest).filter(|_| stream) {
        Store::Streamed(Stream::new(
            Source {
                bytes: Arc::from(bytes),
                format,
                longest,
                len: delays.len(),
                convert,
            },
            working,
            first.clone(),
        ))
    } else {
        // As small as the frames fit: their bytes go with the area.
        let side = scaled(natural, longest);
        let side = side.0.max(side.1) as f64;
        let fit = (side * (MAX_CACHED_BYTES as f64 / total as f64).sqrt()).floor() as u32;
        log::debug!("image: animation over {MAX_CACHED_BYTES} bytes: decoding at {fit}");
        return decode(bytes, format, fit.max(1), false, convert);
    };
    Ok(Some(Decoded {
        first,
        natural,
        animation: Some(Animation {
            delays,
            plays,
            frames,
        }),
    }))
}
