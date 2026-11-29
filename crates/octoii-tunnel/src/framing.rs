//! Bounded length-prefixed binary messages over a bidirectional stream.

use bytes::{Bytes, BytesMut};

use crate::{RecvStream, SendStream, SessionError};

pub const DEFAULT_MAX_FRAME_LEN: usize = 1024 * 1024;
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
pub const MAX_FRAME_CHUNKS: usize = 32 * 1024;
const PREFIX_LEN: usize = size_of::<u32>();
const ABORTED_FRAME: u32 = 0x6f63_0004;

/// A frame could not be written or decoded.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame limit {0} exceeds the supported maximum")]
    Limit(usize),
    #[error("frame length {len} exceeds the limit {limit}")]
    TooLarge { len: usize, limit: usize },
    #[error("received frame exceeds the fragment limit of {MAX_FRAME_CHUNKS}")]
    TooFragmented,
    #[error("stream ended in the middle of a frame")]
    Truncated,
    #[error(transparent)]
    Stream(#[from] SessionError),
}

/// An owned frame whose payload may span multiple QUIC receive buffers.
#[derive(Debug, Default, Clone)]
pub struct Frame {
    first: Bytes,
    rest: Vec<Bytes>,
    len: usize,
}

impl Frame {
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrows the payload fragments in wire order without copying.
    pub fn chunks(&self) -> impl Iterator<Item = &Bytes> {
        std::iter::once(&self.first).filter(|chunk| !chunk.is_empty()).chain(&self.rest)
    }

    /// Returns contiguous bytes, copying only when the payload spans multiple buffers.
    #[must_use]
    pub fn into_bytes(self) -> Bytes {
        if self.rest.is_empty() {
            return self.first;
        }
        let mut bytes = BytesMut::with_capacity(self.len);
        for chunk in self.chunks() {
            bytes.extend_from_slice(chunk);
        }
        bytes.freeze()
    }

    fn push(&mut self, chunk: Bytes) {
        if chunk.is_empty() {
            return;
        }
        self.len += chunk.len();
        if self.first.is_empty() {
            self.first = chunk;
        } else {
            self.rest.push(chunk);
        }
    }
}

impl From<Bytes> for Frame {
    fn from(first: Bytes) -> Self {
        Self {
            len: first.len(),
            first,
            rest: Vec::new(),
        }
    }
}

impl FromIterator<Bytes> for Frame {
    fn from_iter<T: IntoIterator<Item = Bytes>>(iter: T) -> Self {
        let mut frame = Self::default();
        for chunk in iter {
            frame.push(chunk);
        }
        frame
    }
}

/// Binary messages with a four-byte big-endian length and a bounded payload.
#[derive(Debug)]
pub struct FramedStream {
    send: SendStream,
    recv: RecvStream,
    prefix: [u8; PREFIX_LEN],
    prefix_read: usize,
    payload: Frame,
    limit: usize,
}

impl FramedStream {
    #[must_use]
    pub fn new(send: SendStream, recv: RecvStream) -> Self {
        Self {
            send,
            recv,
            prefix: [0; PREFIX_LEN],
            prefix_read: 0,
            payload: Frame::default(),
            limit: DEFAULT_MAX_FRAME_LEN,
        }
    }

    /// Constructs a framed stream with an explicit payload limit.
    ///
    /// # Errors
    /// Returns an error if the requested limit exceeds the supported maximum.
    pub fn with_max_frame_len(send: SendStream, recv: RecvStream, limit: usize) -> Result<Self, FrameError> {
        if limit > MAX_FRAME_LEN {
            return Err(FrameError::Limit(limit));
        }
        Ok(Self {
            limit,
            ..Self::new(send, recv)
        })
    }

    /// Sends a frame. Canceling a write in progress resets the send half.
    ///
    /// # Errors
    /// Returns an error if the payload exceeds the limit or the stream cannot be written.
    pub async fn send(&mut self, frame: impl Into<Frame>) -> Result<(), FrameError> {
        let mut frame = frame.into();
        let prefix = self.check_length(frame.len())?.to_be_bytes();
        let mut write = FrameWrite {
            stream: &mut self.send,
            complete: false,
        };
        write
            .stream
            .write_chunks(&mut [Bytes::copy_from_slice(&prefix), frame.first])
            .await?;
        write.stream.write_chunks(&mut frame.rest).await?;
        write.complete = true;
        Ok(())
    }

    /// Receives one frame or None at a frame boundary followed by FIN. Safe to cancel and resume.
    ///
    /// # Errors
    /// Returns an error if the frame exceeds the payload or fragment limit, is truncated, or cannot be read.
    pub async fn recv(&mut self) -> Result<Option<Frame>, FrameError> {
        while self.prefix_read < PREFIX_LEN {
            let Some(chunk) = self.recv.read_chunk(PREFIX_LEN - self.prefix_read).await? else {
                return if self.prefix_read == 0 {
                    Ok(None)
                } else {
                    Err(FrameError::Truncated)
                };
            };
            let end = self.prefix_read + chunk.len();
            self.prefix[self.prefix_read..end].copy_from_slice(&chunk);
            self.prefix_read = end;
        }

        let len = u32::from_be_bytes(self.prefix) as usize;
        self.check_length(len)?;
        while self.payload.len() < len {
            let Some(chunk) = self.recv.read_chunk(len - self.payload.len()).await? else {
                return Err(FrameError::Truncated);
            };
            if self.payload.rest.len() == MAX_FRAME_CHUNKS - 1 {
                self.payload = Frame::default();
                let _ = self.recv.stop(ABORTED_FRAME);
                return Err(FrameError::TooFragmented);
            }
            self.payload.push(chunk);
        }
        self.prefix_read = 0;
        Ok(Some(std::mem::take(&mut self.payload)))
    }

    /// Finishes sending frames while leaving the receiving half open.
    ///
    /// # Errors
    /// Returns an error if the send half cannot be finished.
    pub fn finish(&mut self) -> Result<(), FrameError> {
        Ok(self.send.finish()?)
    }

    fn check_length(&self, len: usize) -> Result<u32, FrameError> {
        u32::try_from(len)
            .ok()
            .filter(|_| len <= self.limit)
            .ok_or(FrameError::TooLarge { len, limit: self.limit })
    }
}

struct FrameWrite<'a> {
    stream: &'a mut SendStream,
    complete: bool,
}

impl Drop for FrameWrite<'_> {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.stream.reset(ABORTED_FRAME);
        }
    }
}
