//! GIF and WebP decoding with the image crate.
use std::io::Cursor;

use image::{AnimationDecoder, ImageFormat, metadata::LoopCount};

use super::super::{
    decoder::Codec,
    metadata::{AccessMode, Frame, Metadata, frame_delay},
};

pub(in super::super) struct ImageDecoder<'a> {
    bytes: &'a [u8],
    format: ImageFormat,
    frames: image::Frames<'a>,
    plays: u32,
}

impl Codec for ImageDecoder<'_> {
    fn metadata(&self) -> Metadata {
        Metadata {
            plays: self.plays,
            access: AccessMode::Sequential,
        }
    }

    fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        let Some(frame) = self.frames.next() else {
            return Ok(None);
        };
        let frame = frame.map_err(|e| e.to_string())?;
        Ok(Some(Frame {
            delay_ms: frame_delay(frame.delay()),
            pixels: frame.into_buffer(),
        }))
    }

    fn reposition(&mut self, index: usize) -> Result<(), String> {
        debug_assert_eq!(index, 0);
        *self = open(self.bytes, self.format)?.ok_or("not an animation format")?;
        Ok(())
    }
}

/// The container `bytes` start with, if it may hold an animation this
/// runtime decodes (a WebP only with the feature `animation`).
pub(super) fn format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"GIF8") {
        Some(ImageFormat::Gif)
    } else if cfg!(feature = "animation")
        && bytes.len() >= 12
        && bytes.starts_with(b"RIFF")
        && &bytes[8..12] == b"WEBP"
    {
        Some(ImageFormat::WebP)
    } else {
        None
    }
}

/// The frames of `bytes` and its plays (0: forever); `None` for a still
/// WebP.
pub(in super::super) fn open(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<Option<ImageDecoder<'_>>, String> {
    let cursor = Cursor::new(bytes);
    let error = |e: image::ImageError| e.to_string();
    let (frames, loops) = match format {
        ImageFormat::Gif => {
            let decoder = image::codecs::gif::GifDecoder::new(cursor).map_err(error)?;
            let loops = decoder.loop_count();
            (decoder.into_frames(), loops)
        }
        #[cfg(feature = "animation")]
        ImageFormat::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(cursor).map_err(error)?;
            if !decoder.has_animation() {
                return Ok(None);
            }
            let loops = decoder.loop_count();
            (decoder.into_frames(), loops)
        }
        _ => return Err("not an animation format".into()),
    };
    let plays = match loops {
        LoopCount::Infinite => 0,
        // GIF counts repetitions after the first play (as browsers read
        // it), WebP plays.
        LoopCount::Finite(n) if format == ImageFormat::Gif => n.get().saturating_add(1),
        LoopCount::Finite(n) => n.get(),
    };
    Ok(Some(ImageDecoder {
        bytes,
        format,
        frames,
        plays,
    }))
}
