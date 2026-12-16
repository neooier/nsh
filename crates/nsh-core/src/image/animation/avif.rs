//! AVIF sequences have an indexed timeline. Read it without unpacking all frames.
use super::*;
use crabby_avif::{
    AvifError, AvifResult, RepetitionCount, TransferCharacteristics,
    decoder::{Decoder, IO},
    reformat::rgb,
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
    d.settings.image_count_limit = (MAX_FRAMES as u32).try_into().ok();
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
    Ok(shrunk(out, longest))
}

// Round absolute boundaries, so 30 fps doesn't drift by 10 ms per second.
fn delays(d: &Decoder) -> Result<Vec<u32>, String> {
    let mut end = 0u128;
    let mut units = 0u128;
    (0..d.image_count())
        .map(|i| {
            let t = d.nth_image_timing(i).map_err(error)?;
            let scale = u128::from(t.timescale);
            if scale == 0 || t.timescale != d.timescale() {
                return Err("invalid AVIF timescale".into());
            }
            units += u128::from(t.duration_in_timescales);
            let next = ((units * 1000 + scale / 2) / scale).max(end + 1);
            let delay = u32::try_from(next - end).map_err(|_| "AVIF delay overflow")?;
            end = next;
            Ok(delay)
        })
        .collect()
}

// Bound output memory independently from the original-sized decode.
// Reducing the destination cannot make an oversized source safe to decode.
fn plan(
    natural: (u32, u32),
    longest: u32,
    len: usize,
    stream: bool,
) -> Result<(u32, usize), String> {
    let full = (natural.0 as usize)
        .checked_mul(natural.1 as usize)
        .and_then(|n| n.checked_mul(12))
        .filter(|n| *n <= MAX_STREAMING_BYTES)
        .ok_or("AVIF source exceeds working budget")?;
    if len == 1 {
        return Ok((longest, full));
    }
    let size = scaled(natural, longest);
    let mut side = size.0.max(size.1);
    loop {
        if stream {
            if let Some(n) = working_bytes(natural, side) {
                return Ok((side, n));
            }
        } else {
            let (w, h) = scaled(natural, side);
            if len <= MAX_CACHED_BYTES / (w as usize * h as usize * 4) {
                return Ok((side, full));
            }
        }
        if side <= 1 {
            return Err("AVIF exceeds frame budget".into());
        }
        side /= 2;
    }
}

pub(super) fn decode<F: Clone + Send + 'static>(
    bytes: &[u8],
    longest: u32,
    stream: bool,
    convert: fn(RgbaImage) -> F,
) -> Result<Decoded<F>, String> {
    let bytes: Arc<[u8]> = Arc::from(bytes);
    let mut d = open(bytes.clone())?;
    let im = d.image().ok_or("missing AVIF metadata")?;
    let natural = (im.width, im.height);
    let len = d.image_count() as usize;
    if len == 0 || len > MAX_FRAMES || natural.0 == 0 || natural.1 == 0 {
        return Err("invalid AVIF dimensions or frame count".into());
    }
    let (longest, working) = plan(natural, longest, len, stream)?;
    let first = convert(pixels(&mut d, 0, longest)?);
    if len == 1 {
        return Ok(Decoded {
            first,
            natural,
            animation: None,
        });
    }
    let delays = delays(&d)?;
    let plays = match d.repetition_count() {
        RepetitionCount::Finite(n) => n.checked_add(1).ok_or("AVIF loop count overflow")?,
        RepetitionCount::Infinite | RepetitionCount::Unknown => 0,
    };
    let frames = if stream {
        Store::Streamed(Stream::new(
            Source {
                bytes,
                format: ImageFormat::Avif,
                longest,
                len,
                convert,
            },
            working,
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

pub(super) fn read<F>(
    session: &mut Option<Decoder>,
    source: &Source<F>,
    index: usize,
) -> Result<F, String> {
    if session.is_none() {
        *session = Some(open(source.bytes.clone())?);
    }
    pixels(
        session.as_mut().ok_or("missing AVIF decoder")?,
        index,
        source.longest,
    )
    .map(source.convert)
}

#[cfg(test)]
mod tests {
    use super::*;
    const SEQ: &[u8] = include_bytes!("fixtures/sequence.avif");
    #[test]
    fn static_and_invalid() {
        let still = include_bytes!("fixtures/still.avif");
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
    fn sequence_and_seek() {
        assert_eq!(format(SEQ), Some(ImageFormat::Avif));
        let a = super::super::decode(SEQ, ImageFormat::Avif, 0, true, Arc::new)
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
        let mut bytes = include_bytes!("fixtures/vfr.avif").to_vec();
        bytes[8..12].copy_from_slice(b"avif");
        let a = decode(&bytes, 0, true, Arc::new)
            .unwrap()
            .animation
            .unwrap();
        assert_eq!(a.delays, [20, 50, 30, 10]);
    }

    #[test]
    fn output_budget() {
        let (longest, cost) = plan((3840, 2160), 0, 120, true).unwrap();
        assert!(longest < 3840 && longest > 0 && cost <= MAX_STREAMING_BYTES);
        assert!(plan((8192, 8192), 16, 2, true).is_err());
    }

    #[test]
    fn ten_bit_sdr_and_fast_timing() {
        let bytes = include_bytes!("fixtures/ten.avif");
        let a = decode(bytes, 0, false, Arc::new)
            .unwrap()
            .animation
            .unwrap();
        assert_eq!(a.delays, [8, 9, 8]);
        assert_eq!(a.frame(1).dimensions(), (64, 48));
    }

    #[test]
    fn alpha_is_straight() {
        let bytes = include_bytes!("fixtures/alpha.avif");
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
