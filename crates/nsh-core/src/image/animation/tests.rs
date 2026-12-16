use std::time::{Duration, Instant};

use super::{
    budget::{release, reserve},
    decoder::read,
    *,
};

/// A GIF of `count` frames `side` pixels square, frame `i` red `i`.
fn gif(side: u32, count: u8) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
        for i in 0..count {
            let pixels = RgbaImage::from_pixel(side, side, image::Rgba([i, 0, 0, 255]));
            encoder
                .encode_frame(image::Frame::from_parts(
                    pixels,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(100, 1),
                ))
                .unwrap();
        }
    }
    bytes
}

fn rgba(image: RgbaImage) -> Arc<RgbaImage> {
    Arc::new(image)
}

/// The frame `index` shows once its stream decoded it.
fn frame_when_ready(animation: &Animation<Arc<RgbaImage>>, index: usize) -> Arc<RgbaImage> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let frame = animation.frame(index);
        if frame.get_pixel(0, 0)[0] == index as u8 {
            return frame;
        }
        assert!(Instant::now() < deadline, "frame {index} never decoded");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn times_frames() {
    assert_eq!(frame_delay(image::Delay::from_numer_denom_ms(70, 1)), 70);
    assert_eq!(frame_delay(image::Delay::from_numer_denom_ms(0, 1)), 100);
    assert_eq!(frame_delay(image::Delay::from_numer_denom_ms(10, 1)), 100);
    assert_eq!(frame_delay(image::Delay::from_numer_denom_ms(41, 2)), 20);
}

#[test]
fn sniffs_animated_formats() {
    assert_eq!(format(b"GIF89a..."), Some(ImageFormat::Gif));
    // A WebP is one only where its decoder is linked.
    assert_eq!(
        format(b"RIFF\0\0\0\0WEBPVP8X"),
        cfg!(feature = "animation").then_some(ImageFormat::WebP)
    );
    assert_eq!(format(b"\x89PNG\r\n"), None);
    assert_eq!(format(b"RIFF"), None);
}

#[test]
fn small_animations_keep_their_frames() {
    let decoded = decode(&gif(16, 3), ImageFormat::Gif, 0, true, rgba)
        .unwrap()
        .unwrap();
    let animation = decoded.animation.unwrap();
    assert!(!animation.streams());
    assert_eq!((animation.len(), animation.held_frames()), (3, 3));
    assert_eq!(animation.delays, [100, 100, 100]);
    assert_eq!(animation.frame(2).get_pixel(0, 0)[0], 2);
}

#[test]
fn large_animations_stream_at_the_size_shown() {
    // 14 frames of 1024² take 56 MiB: over the cache, they stream at
    // full size rather than at half.
    let decoded = decode(&gif(1024, 14), ImageFormat::Gif, 1024, true, rgba)
        .unwrap()
        .unwrap();
    assert_eq!(decoded.first.dimensions(), (1024, 1024));
    let animation = decoded.animation.unwrap();
    assert!(animation.streams());
    assert_eq!(animation.len(), 14);
    for index in (0..14).chain(0..2) {
        let frame = frame_when_ready(&animation, index);
        assert_eq!(frame.dimensions(), (1024, 1024));
    }
}

#[test]
fn without_streaming_large_animations_decode_as_small_as_they_fit() {
    let decoded = decode(&gif(1024, 14), ImageFormat::Gif, 1024, false, rgba)
        .unwrap()
        .unwrap();
    let animation = decoded.animation.unwrap();
    assert!(!animation.streams());
    assert_eq!(animation.len(), 14);
    let side = animation.frame(0).width();
    assert!(side < 1024 && 14 * side as usize * side as usize * 4 <= MAX_CACHED_BYTES);
}

#[test]
fn streamed_frames_match_decoded_ones() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/gallery/bounce.gif");
    let bytes = std::fs::read(path).unwrap();
    let cached = decode(&bytes, ImageFormat::Gif, 32, true, rgba)
        .unwrap()
        .unwrap()
        .animation
        .unwrap();
    let source = Source {
        bytes: Arc::from(&bytes[..]),
        format: ImageFormat::Gif,
        longest: 32,
        len: cached.len(),
        convert: rgba,
    };
    let mut decoder = None;
    // In order, after a loop, and from a frame before the decoder's.
    for index in (0..cached.len()).chain([0, 2, 1]) {
        let frame = read(&mut decoder, &source, index).unwrap();
        assert_eq!(*frame, *cached.frame(index), "frame {index}");
    }
}

#[test]
fn streams_share_their_working_memory() {
    let mut taken = 0;
    while reserve(1) {
        taken += 1;
    }
    assert!(taken <= MAX_STREAMS);
    for _ in 0..taken {
        release(1);
    }
    assert!(working_bytes((1600, 920), 1200).is_some());
    assert!(working_bytes((8192, 8192), 8192).is_none());
}
