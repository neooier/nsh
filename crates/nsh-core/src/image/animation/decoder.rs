//! Frame access for stream workers.
use std::{io::Cursor, sync::Arc};

use image::{AnimationDecoder, ImageFormat};

pub(super) use super::codecs::image_rs::open;
use super::{shrunk, stream::Source};

/// Frame `index` of `source`, read on from where `decoder` is (from the
/// start when it is past it: GIF frames build on the ones before).
pub(super) fn read<F>(
    decoder: &mut Option<(image::Frames<'static>, usize)>,
    source: &Source<F>,
    index: usize,
) -> Result<F, String> {
    if decoder.as_ref().is_none_or(|&(_, at)| at > index) {
        let bytes = OwnedBytes(source.bytes.clone());
        let frames = match source.format {
            ImageFormat::Gif => image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
                .map_err(|e| e.to_string())?
                .into_frames(),
            #[cfg(feature = "animation")]
            ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))
                .map_err(|e| e.to_string())?
                .into_frames(),
            _ => return Err("not an animation format".into()),
        };
        *decoder = Some((frames, 0));
    }
    let (frames, at) = decoder.as_mut().expect("opened");
    loop {
        let frame = frames
            .next()
            .ok_or("the animation ended early")?
            .map_err(|e| e.to_string())?;
        *at += 1;
        if *at > index {
            return Ok((source.convert)(shrunk(
                frame.into_buffer(),
                source.longest,
            )));
        }
    }
}

/// The encoded bytes a stream's decoder reads, shared with the stream.
struct OwnedBytes(Arc<[u8]>);

impl AsRef<[u8]> for OwnedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
