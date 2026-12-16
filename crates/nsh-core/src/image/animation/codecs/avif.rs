//! AVIF sequences have an indexed timeline. Read it without unpacking all frames.
use crabby_avif::{
    AvifError, AvifResult, RepetitionCount, TransferCharacteristics,
    decoder::{Decoder, IO},
    reformat::rgb,
};

use super::super::{
    decoder::Codec,
    metadata::{AccessMode, Frame, MAX_DIMENSION, Metadata},
    *,
};

pub(super) fn matches(bytes: &[u8]) -> bool {
    bytes.get(4..8) == Some(b"ftyp") && Decoder::peek_compatible_file_type(bytes)
}

// The stream worker can reopen the decoder after idling without copying the file.
struct Input(Arc<[u8]>);
impl IO for Input {
    fn read(&mut self, offset: u64, size: usize) -> AvifResult<&[u8]> {
        let start = usize::try_from(offset).map_err(|_| AvifError::NoContent)?;
        let tail = self.0.get(start..).ok_or(AvifError::NoContent)?;
        Ok(&tail[..size.min(tail.len())])
    }
    fn size_hint(&self) -> u64 {
        self.0.len() as u64
    }
    fn persistent(&self) -> bool {
        true
    }
}

fn error(e: AvifError) -> String {
    format!("AVIF: {e:?}")
}

fn open(bytes: Arc<[u8]>) -> Result<Decoder, String> {
    let mut d = Decoder::default();
    d.settings.image_dimension_limit = MAX_DIMENSION.try_into().ok();
    d.settings.image_size_limit = (MAX_DIMENSION * MAX_DIMENSION).try_into().ok();
    // Bound the container's sample tables independently of our playback
    // limit. A longer sequence may still supply a poster.
    d.settings.image_count_limit = std::num::NonZeroU32::new(65_536);
    d.settings.max_threads = 1;
    d.settings.ignore_exif = true;
    d.settings.ignore_xmp = true;
    d.set_io(Box::new(Input(bytes)));
    d.parse().map_err(error)?;
    if d.image_count() == 1 && d.image().is_some_and(|im| im.image_sequence_track_present) {
        d.settings.source = crabby_avif::decoder::Source::Tracks;
        d.parse().map_err(error)?;
    }
    Ok(d)
}

fn pixels(d: &mut Decoder, index: usize, longest: u32) -> Result<RgbaImage, String> {
    let index = index as u32;
    if d.image_index() + 1 == index as i32 {
        d.next_image()
    } else {
        d.nth_image(index)
    }
    .map_err(error)?;
    let yuv = d.image().ok_or("missing AVIF image")?;
    if matches!(
        yuv.transfer_characteristics,
        TransferCharacteristics::Pq | TransferCharacteristics::Hlg
    ) {
        return Err("HDR AVIF requires tone mapping".into());
    }
    let mut rgb = rgb::Image::create_from_yuv(yuv);
    rgb.depth = 8;
    rgb.allocate().map_err(error)?;
    rgb.convert_from_yuv(yuv).map_err(error)?;
    let Some(crabby_avif::utils::pixels::Pixels::Buffer(data)) = rgb.pixels else {
        return Err("AVIF decoder returned an unexpected pixel buffer".into());
    };
    if rgb.row_bytes != rgb.width * 4 {
        return Err("unexpected AVIF stride".into());
    }
    let out = RgbaImage::from_raw(rgb.width, rgb.height, data).ok_or("short AVIF frame")?;
    let out = shrunk(out, longest);
    orient(out, yuv.irot_angle, yuv.imir_axis)
}

// AVIF specifies counterclockwise quarter turns followed by mirroring.
fn orient(
    mut pixels: RgbaImage,
    rotation: Option<u8>,
    mirror: Option<u8>,
) -> Result<RgbaImage, String> {
    use image::imageops;
    match rotation.unwrap_or(0) {
        0 => {}
        1 => pixels = imageops::rotate270(&pixels),
        2 => imageops::rotate180_in_place(&mut pixels),
        3 => pixels = imageops::rotate90(&pixels),
        _ => return Err("invalid AVIF rotation".into()),
    }
    match mirror {
        None => {}
        Some(0) => imageops::flip_vertical_in_place(&mut pixels),
        Some(1) => imageops::flip_horizontal_in_place(&mut pixels),
        _ => return Err("invalid AVIF mirror".into()),
    }
    Ok(pixels)
}

// Keep exact boundaries for the playback clock. The millisecond delays
// remain available to callers of the original Animation API.
fn schedule(d: &Decoder) -> Result<(indexed::Schedule, Vec<u32>), String> {
    let scale = u128::from(d.timescale());
    if scale == 0 || scale > u128::from(u32::MAX) {
        return Err("invalid AVIF timescale".into());
    }
    let mut ends = Vec::with_capacity(d.image_count() as usize);
    let mut delays = Vec::with_capacity(ends.capacity());
    let (mut units, mut end, mut ms, mut repaired) = (0u128, 0u128, 0u128, 0);
    for i in 0..d.image_count() {
        let t = d.nth_image_timing(i).map_err(error)?;
        if u128::from(t.timescale) != scale || u128::from(t.pts_in_timescales) != units {
            return Err("invalid AVIF timestamp".into());
        }
        let duration = u128::from(t.duration_in_timescales);
        // At most MAX_FRAMES u64 durations scaled by 1000 fit in u128.
        units += duration;
        end += if duration == 0 {
            repaired += 1;
            scale
        } else {
            duration * 1000
        };
        ends.push(end);
        let next = ((end + scale / 2) / scale).max(ms + 1);
        delays.push(u32::try_from(next - ms).map_err(|_| "AVIF delay overflow")?);
        ms = next;
    }
    if repaired > 0 {
        log::debug!("image: repaired {repaired} zero AVIF delays");
    }
    let plays = plays(d)?;
    Ok((indexed::Schedule { scale, ends, plays }, delays))
}

fn plays(d: &Decoder) -> Result<u32, String> {
    Ok(match d.repetition_count() {
        RepetitionCount::Finite(n) => n.checked_add(1).ok_or("AVIF loop count overflow")?,
        RepetitionCount::Infinite | RepetitionCount::Unknown => 0,
    })
}

struct Plan {
    working: usize,
    keep: bool,
    poster: bool,
}

// Estimate a single-threaded AV1 decoder separately from displayed frames.
// Allow for aligned planes, a current picture, eight reference slots, a
// full-size RGBA conversion and the displayed and in-flight outputs.
// Small sequences reserve their lazy cache separately in the picture cost.
fn plan(im: &crabby_avif::image::Image, longest: u32, len: usize) -> Result<Plan, String> {
    use crabby_avif::PixelFormat;
    let (w, h) = (im.width as usize, im.height as usize);
    if w == 0 || h == 0 || w.max(h) > MAX_DIMENSION as usize || len == 0 {
        return Err("invalid AVIF dimensions or frame count".into());
    }
    let (tw, th) = scaled((im.width, im.height), longest);
    let output = tw as usize * th as usize * 4;
    let chroma = match im.yuv_format {
        PixelFormat::Yuv400 => 0,
        PixelFormat::Yuv420 => 1,
        PixelFormat::Yuv422 => 2,
        _ => 4,
    };
    let plane =
        w.next_multiple_of(128) * h.next_multiple_of(128) * if im.depth > 8 { 2 } else { 1 };
    let picture = plane / 2 * (2 + chroma + 2 * usize::from(im.alpha_present));
    // A quarter turn needs another output buffer, including on a poster.
    let rotate = if matches!(im.irot_angle, Some(1 | 3)) {
        output
    } else {
        0
    };
    let first = picture + w * h * 4 + output + rotate;
    if first > MAX_STREAMING_BYTES {
        return Err("AVIF first frame exceeds working budget".into());
    }
    let working = first
        .saturating_add(picture.saturating_mul(8))
        .saturating_add(output);
    Ok(Plan {
        working,
        keep: len <= MAX_CACHED_BYTES / output,
        poster: len > MAX_FRAMES || working > MAX_STREAMING_BYTES,
    })
}

pub(in super::super) fn decode<F: Clone + Send + 'static>(
    bytes: &[u8],
    longest: u32,
    stream: bool,
    convert: fn(RgbaImage) -> F,
) -> Result<Decoded<F>, String> {
    let bytes: Arc<[u8]> = Arc::from(bytes);
    let mut d = open(bytes.clone())?;
    let im = d.image().ok_or("missing AVIF metadata")?;
    let natural = if matches!(im.irot_angle, Some(1 | 3)) {
        (im.height, im.width)
    } else {
        (im.width, im.height)
    };
    let len = d.image_count() as usize;
    let plan = plan(im, longest, len)?;
    let poster = len == 1 || plan.poster || (!stream && !plan.keep);
    let timing = if poster { None } else { Some(schedule(&d)?) };
    let first = convert(pixels(&mut d, 0, longest)?);
    let Some((schedule, delays)) = timing else {
        if len > 1 {
            log::debug!(
                "image: AVIF poster only ({len} frames, {} working bytes)",
                plan.working
            );
        }
        return Ok(Decoded {
            first,
            natural,
            animation: None,
        });
    };
    let plays = schedule.plays;
    let frames = if stream {
        Store::Indexed(indexed::Indexed::new(
            Source {
                bytes,
                format: ImageFormat::Avif,
                longest,
                len,
                convert,
            },
            schedule,
            plan.working,
            plan.keep,
            first.clone(),
        ))
    } else {
        let mut frames = Vec::with_capacity(len);
        frames.push(first.clone());
        for i in 1..len {
            frames.push(convert(pixels(&mut d, i, longest)?));
        }
        Store::Cached(frames)
    };
    Ok(Decoded {
        first,
        natural,
        animation: Some(Animation {
            delays,
            plays,
            frames,
        }),
    })
}

// A worker owns the native cursor. The resource already owns timing, so
// seeking does not rebuild a delay table for every view.
struct Session {
    decoder: Decoder,
    next: usize,
    plays: u32,
    longest: u32,
}

pub(super) fn session(
    bytes: Arc<[u8]>,
    longest: u32,
) -> Result<decoder::Decoder<impl Codec>, String> {
    let decoder = open(bytes)?;
    let plays = plays(&decoder)?;
    Ok(decoder::Decoder::new(Session {
        decoder,
        next: 0,
        longest,
        plays,
    }))
}

impl Codec for Session {
    fn metadata(&self) -> Metadata {
        Metadata {
            plays: self.plays,
            access: AccessMode::Indexed,
        }
    }

    fn reposition(&mut self, index: usize) -> Result<(), String> {
        if index >= self.decoder.image_count() as usize {
            return Err("AVIF frame outside sequence".into());
        }
        self.next = index;
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        if self.next >= self.decoder.image_count() as usize {
            return Ok(None);
        }
        let pixels = pixels(&mut self.decoder, self.next, self.longest)?;
        self.next += 1;
        let t = self
            .decoder
            .nth_image_timing((self.next - 1) as u32)
            .map_err(error)?;
        let delay_ms = u32::try_from(
            (u128::from(t.duration_in_timescales) * 1000)
                .checked_div(t.timescale.into())
                .ok_or("invalid AVIF timescale")?
                .max(1),
        )
        .map_err(|_| "AVIF delay overflow")?;
        Ok(Some(Frame { pixels, delay_ms }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    const SEQ: &[u8] = include_bytes!("../fixtures/sequence.avif");
    #[test]
    fn six_hundred_frames_decode_only_the_poster_before_playback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let bytes = include_bytes!("../fixtures/long.avif");
        let decoded = decode(bytes, 0, true, |rgba| {
            COUNT.fetch_add(1, Ordering::Relaxed);
            Arc::new(rgba)
        })
        .unwrap();
        let animation = decoded.animation.unwrap();
        assert_eq!(animation.len(), MAX_FRAMES);
        assert!(animation.delays.iter().all(|&ms| ms == 20));
        assert_eq!(COUNT.load(Ordering::Relaxed), 1);
        let d = open(Arc::from(&bytes[..])).unwrap();
        assert!(plan(d.image().unwrap(), 0, MAX_FRAMES + 1).unwrap().poster);
    }

    #[test]
    fn rotated_canvas_and_mirrored_pixels() {
        let image = decode(
            include_bytes!("../fixtures/rotated.avif"),
            10,
            true,
            Arc::new,
        )
        .unwrap();
        assert_eq!(image.natural, (12, 20));
        assert_eq!(image.first.dimensions(), (6, 10));
        let pixels = RgbaImage::from_fn(2, 3, |x, y| image::Rgba([(x + y * 2) as u8, 0, 0, 255]));
        let oriented = orient(pixels, Some(1), Some(0)).unwrap();
        assert_eq!(oriented.dimensions(), (3, 2));
        assert_eq!(
            oriented.pixels().map(|p| p.0[0]).collect::<Vec<_>>(),
            [0, 2, 4, 1, 3, 5]
        );
    }

    #[test]
    fn twelve_bit_prediction_and_indexed_seek() {
        let bytes = include_bytes!("../fixtures/twelve.avif");
        let a = decode(bytes, 0, false, Arc::new)
            .unwrap()
            .animation
            .unwrap();
        assert_eq!(a.delays, [42, 41, 42]);
        let mut session = session(Arc::from(&bytes[..]), 0).unwrap();
        for i in [2, 0, 1, 2, 1] {
            assert_eq!(session.frame_at(i).unwrap().pixels, *a.frame(i));
        }
    }

    #[test]
    fn static_and_invalid() {
        let still = include_bytes!("../fixtures/still.avif");
        assert_eq!(format(still), Some(ImageFormat::Avif));
        let image = decode(still, 16, true, Arc::new).unwrap();
        assert!(image.animation.is_none());
        assert_eq!(image.natural, (32, 24));
        assert_eq!(image.first.dimensions(), (16, 12));
        let [r, g, b, a] = image.first.get_pixel(0, 0).0;
        assert!(r > 240 && g < 10 && b < 10 && a == 255);
        assert!(decode(&SEQ[..64], 0, true, Arc::new).is_err());
        assert!(!matches(b"\x00\x00\x00\x10ftypisom0000"));
    }
    #[test]
    #[ignore = "requires independent libavif RGBA output (docs/dev/images.md)"]
    fn compare_libavif() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for name in [
            "still", "sequence", "vfr", "alpha", "ten", "twelve", "sixty",
        ] {
            let bytes =
                std::fs::read(dir.join(format!("src/image/animation/fixtures/{name}.avif")))
                    .unwrap();
            let expected =
                std::fs::read(dir.join(format!("../../.nsh/avif-reference/{name}.rgba"))).unwrap();
            let mut d = open(bytes.into()).unwrap();
            let mut offset = 0;
            let mut worst = [0u8; 4];
            for index in 0..d.image_count() {
                let rgba = pixels(&mut d, index as usize, 0).unwrap();
                for (i, &value) in rgba.as_raw().iter().enumerate() {
                    let diff = value.abs_diff(expected[offset + i]);
                    worst[i % 4] = worst[i % 4].max(diff);
                }
                offset += rgba.as_raw().len();
            }
            assert_eq!(offset, expected.len());
            eprintln!("{name}: {worst:?}");
            assert_eq!(worst[3], 0);
            assert!(worst[..3].iter().all(|&v| v <= 1), "{name}: {worst:?}");
        }
    }

    #[test]
    fn sixty_fps_keeps_fractional_boundaries() {
        let bytes = include_bytes!("../fixtures/sixty.avif");
        let a = decode(bytes, 0, true, Arc::new).unwrap().animation.unwrap();
        assert_eq!(a.delays, [17, 16, 17, 17, 16, 17]);
        let mut cursor = a.playback(|| {}).unwrap();
        assert_eq!(
            cursor.advance(Duration::ZERO),
            Some(Duration::from_nanos(16_666_667))
        );
        assert_eq!(
            cursor.advance(Duration::from_millis(50)),
            Some(Duration::from_nanos(16_666_667))
        );
    }

    #[test]
    fn sequence_and_seek() {
        assert_eq!(format(SEQ), Some(ImageFormat::Avif));
        let a = super::super::super::decode(SEQ, ImageFormat::Avif, 0, true, Arc::new)
            .unwrap()
            .unwrap()
            .animation
            .unwrap();
        assert!(a.streams());
        assert_eq!(a.delays, [33, 34, 33, 33, 34, 33]);
        let reference = decode(SEQ, 0, false, Arc::new).unwrap().animation.unwrap();
        assert_ne!(reference.frame(0), reference.frame(5));
        let mut d = open(Arc::from(SEQ)).unwrap();
        for i in [0, 1, 5, 0, 4, 2, 3] {
            assert_eq!(pixels(&mut d, i, 0).unwrap(), *reference.frame(i));
        }
        for i in [0, 1, 2, 3, 4, 5, 0, 2, 1] {
            let start = std::time::Instant::now();
            while a.frame(i) != reference.frame(i) {
                assert!(start.elapsed() < Duration::from_secs(3), "frame {i}");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
    #[test]
    fn variable_delays_and_compatible_brand() {
        let mut bytes = include_bytes!("../fixtures/vfr.avif").to_vec();
        bytes[8..12].copy_from_slice(b"avif");
        let a = decode(&bytes, 0, true, Arc::new)
            .unwrap()
            .animation
            .unwrap();
        assert_eq!(a.delays, [20, 50, 30, 10]);
    }

    #[test]
    fn output_budget() {
        let mut d = open(Arc::from(SEQ)).unwrap();
        d.next_image().unwrap();
        let mut im = d.nth_image_properties(0).unwrap();
        im.width = 3840;
        im.height = 2160;
        im.yuv_format = crabby_avif::PixelFormat::Yuv420;
        assert!(plan(&im, 0, 120).unwrap().poster);
        assert!(plan(&im, 64, 120).unwrap().poster);
        im.width = 8192;
        im.height = 8192;
        assert!(plan(&im, 16, 2).is_err());
    }

    #[test]
    fn ten_bit_sdr_and_fast_timing() {
        let bytes = include_bytes!("../fixtures/ten.avif");
        let a = decode(bytes, 0, false, Arc::new)
            .unwrap()
            .animation
            .unwrap();
        assert_eq!(a.delays, [8, 9, 8]);
        assert_eq!(a.frame(1).dimensions(), (64, 48));
    }

    #[test]
    fn alpha_is_straight() {
        let bytes = include_bytes!("../fixtures/alpha.avif");
        let a = decode(bytes, 0, false, Arc::new)
            .unwrap()
            .animation
            .unwrap();
        assert_eq!(a.len(), 3);
        for frame in a.cached() {
            let [r, _, _, a] = frame.get_pixel(0, 0).0;
            assert!(r > 240 && (124..=130).contains(&a), "{r} {a}");
        }
    }
}
