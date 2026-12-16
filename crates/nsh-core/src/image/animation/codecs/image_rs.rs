//! GIF and WebP decoding with the image crate.
use std::io::Cursor;

use image::{AnimationDecoder, ImageFormat, metadata::LoopCount};

/// The container `bytes` start with, if it may hold an animation this
/// runtime decodes (a WebP only with the feature `animation`).
pub fn format(bytes: &[u8]) -> Option<ImageFormat> {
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
) -> Result<Option<(image::Frames<'_>, u32)>, String> {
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
    Ok(Some((frames, plays)))
}
