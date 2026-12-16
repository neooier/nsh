use std::time::{Duration, Instant};

use super::{
    budget::{release, reserve},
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

// SHA-256 of the concatenated RGBA frames from the pre-refactor loader.
// Compare the worker's individual frames too, including skips and rewinds.
fn check_sequence(bytes: &[u8], format: ImageFormat, count: usize, hashes: [&str; 2]) {
    use sha2::{Digest, Sha256};
    for (side, hash) in [0, 32].into_iter().zip(hashes) {
        let decoded = decode(bytes, format, side, true, rgba).unwrap().unwrap();
        assert_eq!(decoded.natural, (192, 192));
        let cached = decoded.animation.unwrap();
        assert_eq!(cached.plays, 0);
        assert_eq!(cached.delays, vec![40; count]);
        assert_eq!(cached.cached().len(), count);
        assert!(Arc::ptr_eq(&decoded.first, &cached.frame(0)));
        let mut digest = Sha256::new();
        for frame in cached.cached() {
            digest.update(frame.as_raw());
        }
        let mut actual = String::with_capacity(64);
        for byte in digest.finalize() {
            use std::fmt::Write;
            write!(&mut actual, "{byte:02x}").unwrap();
        }
        assert_eq!(actual, hash);
        let mut read = decoder::reader(bytes, format);
        for index in (0..count).chain([0, 2, 1, count - 1, 0]) {
            let frame = read(index).unwrap();
            assert_eq!(frame.delay_ms, cached.delays[index]);
            assert_eq!(
                shrunk(frame.pixels, side),
                *cached.frame(index),
                "frame {index}"
            );
        }
    }
}

const BOUNCE: &[u8] = include_bytes!("../../../../../examples/gallery/bounce.gif");
#[cfg(feature = "animation")]
const SPINNER: &[u8] = include_bytes!("../../../../../examples/gallery/spinner.webp");

#[test]
fn streamed_frames_match_decoded_ones() {
    check_sequence(
        BOUNCE,
        ImageFormat::Gif,
        18,
        [
            "88b828c0ee1a72909916f849b11cfcde2e7d51ed39f17f3a92bde3b1674d6a48",
            "3636474b00aa2cb641e603008baa839a0cf9270d62d95931aa015cfa43a5e55e",
        ],
    );
    #[cfg(feature = "animation")]
    check_sequence(
        SPINNER,
        ImageFormat::WebP,
        24,
        [
            "7f90a9855fd86b85c72c25e8b0827bd8adf647dfdfc40bd93b4b948392f5f604",
            "2c4dbc7bbeaf11cab611514de2bd79c10a2d1c14e01837b61f92eec2340288e4",
        ],
    );
}

#[test]
fn finite_loops_and_short_delays() {
    // GIF's NETSCAPE extension counts repeats after the first play.
    let mut gif = BOUNCE.to_vec();
    assert_eq!(&gif[22..33], b"NETSCAPE2.0");
    gif[35] = 2;
    gif[42] = 1; // 10 ms in hundredths of a second.
    let a = decode(&gif, ImageFormat::Gif, 16, true, rgba)
        .unwrap()
        .unwrap()
        .animation
        .unwrap();
    assert_eq!(a.plays, 3);
    assert_eq!(&a.delays[..2], &[100, 40]);
    #[cfg(feature = "animation")]
    {
        // WebP's ANIM chunk counts total plays. ANMF uses milliseconds.
        let mut webp = SPINNER.to_vec();
        assert_eq!(&webp[30..34], b"ANIM");
        assert_eq!(&webp[44..48], b"ANMF");
        webp[42] = 2;
        webp[64] = 19;
        let a = decode(&webp, ImageFormat::WebP, 16, true, rgba)
            .unwrap()
            .unwrap()
            .animation
            .unwrap();
        assert_eq!(a.plays, 2);
        assert_eq!(&a.delays[..2], &[100, 40]);
    }
}

#[cfg(feature = "animation")]
#[test]
fn still_webp_stays_on_the_static_path() {
    use image::ImageEncoder;
    let mut bytes = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut bytes)
        .write_image(&[31, 42, 53, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .unwrap();
    assert_eq!(format(&bytes), Some(ImageFormat::WebP));
    assert!(
        decode(&bytes, ImageFormat::WebP, 0, true, rgba)
            .unwrap()
            .is_none()
    );
}

#[test]
fn indexed_seeks_skip_intermediate_pixels() {
    use super::{
        decoder::{Codec, Decoder},
        metadata::{AccessMode, Frame, Metadata},
    };
    struct Indexed<'a> {
        next: usize,
        reads: &'a mut Vec<usize>,
        seeks: &'a mut Vec<usize>,
    }
    impl Codec for Indexed<'_> {
        fn metadata(&self) -> Metadata {
            Metadata {
                plays: 1,
                access: AccessMode::Indexed,
            }
        }
        fn next_frame(&mut self) -> Result<Option<Frame>, String> {
            self.reads.push(self.next);
            self.next += 1;
            Ok(Some(Frame {
                pixels: RgbaImage::new(1, 1),
                delay_ms: 8,
            }))
        }
        fn reposition(&mut self, index: usize) -> Result<(), String> {
            self.seeks.push(index);
            self.next = index;
            Ok(())
        }
    }
    let (mut reads, mut seeks) = (Vec::new(), Vec::new());
    let mut session = Decoder::new(Indexed {
        next: 0,
        reads: &mut reads,
        seeks: &mut seeks,
    });
    for index in [0, 1, 599, 0, 42, 43] {
        assert_eq!(session.frame_at(index).unwrap().delay_ms, 8);
    }
    assert_eq!(reads, [0, 1, 599, 0, 42, 43]);
    assert_eq!(seeks, [599, 0, 42]);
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
