//! Container detection and codec implementations.
use image::ImageFormat;
#[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
pub(super) mod avif;
mod image_rs;
pub(super) use image_rs::open;

/// The container recognized by a decoder enabled on this target.
pub fn format(bytes: &[u8]) -> Option<ImageFormat> {
    #[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
    if avif::matches(bytes) {
        return Some(ImageFormat::Avif);
    }
    image_rs::format(bytes)
}

#[cfg(all(feature = "avif", any(windows, target_os = "linux")))]
pub(super) fn open_indexed(
    bytes: std::sync::Arc<[u8]>,
    format: ImageFormat,
    longest: u32,
) -> Result<super::decoder::Decoder<impl super::decoder::Codec>, String> {
    match format {
        ImageFormat::Avif => avif::session(bytes, longest),
        _ => Err("not an indexed animation format".into()),
    }
}
