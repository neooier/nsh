//! The same session drives the initial scan and a worker's frame requests.
//! Each session borrows its input for its lifetime, including after a rewind.
use image::ImageFormat;

use super::{
    codecs,
    metadata::{AccessMode, Frame, Metadata},
};

pub(super) trait Codec {
    fn metadata(&self) -> Metadata;
    fn next_frame(&mut self) -> Result<Option<Frame>, String>;
    /// Position the next read. Sequential codecs receive only index zero.
    fn reposition(&mut self, index: usize) -> Result<(), String>;
}

pub(super) fn open(
    bytes: &[u8],
    format: ImageFormat,
) -> Result<Option<Decoder<impl Codec + '_>>, String> {
    Ok(codecs::open(bytes, format)?.map(Decoder::new))
}

/// Open only on the first actual request. A worker may be cancelled or
/// find its lookahead already full before it needs a decoder.
pub(super) fn reader(
    bytes: &[u8],
    format: ImageFormat,
) -> impl FnMut(usize) -> Result<Frame, String> + '_ {
    let mut session = None;
    move |index| {
        let decoder = match &mut session {
            Some(decoder) => decoder,
            None => session.insert(open(bytes, format)?.ok_or("not an animation format")?),
        };
        decoder.frame_at(index)
    }
}

pub(super) struct Decoder<C> {
    codec: C,
    next: usize,
}

impl<C: Codec> Decoder<C> {
    pub(super) fn new(codec: C) -> Self {
        Self { codec, next: 0 }
    }

    pub(super) fn metadata(&self) -> Metadata {
        self.codec.metadata()
    }

    pub(super) fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        let frame = self.codec.next_frame()?;
        if frame.is_some() {
            self.next += 1;
        }
        Ok(frame)
    }

    fn reset(&mut self) -> Result<(), String> {
        self.codec.reposition(0)?;
        self.next = 0;
        Ok(())
    }

    fn seek(&mut self, index: usize) -> Result<(), String> {
        if self.next == index {
            return Ok(());
        }
        if self.metadata().access == AccessMode::Indexed {
            self.codec.reposition(index)?;
            self.next = index;
            return Ok(());
        }
        // Composited frames depend on earlier ones. A backwards request
        // reopens the input, a forward skip preserves the current canvas.
        if self.next > index {
            self.reset()?;
        }
        while self.next < index {
            self.next_frame()?.ok_or("the animation ended early")?;
        }
        Ok(())
    }

    pub(super) fn frame_at(&mut self, index: usize) -> Result<Frame, String> {
        self.seek(index)?;
        self.next_frame()?
            .ok_or_else(|| "the animation ended early".into())
    }
}
