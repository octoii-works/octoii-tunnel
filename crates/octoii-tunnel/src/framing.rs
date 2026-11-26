//! Bounded length-prefixed binary messages over a bidirectional stream.

use bytes::{Buf as _, Bytes, BytesMut};

use crate::{RecvStream, SendStream, SessionError};

pub const DEFAULT_MAX_FRAME_LEN: usize = 1024 * 1024;
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
const PREFIX_LEN: usize = size_of::<u32>();
const ABORTED_FRAME: u32 = 0x6f63_0004;

/// A frame could not be written or decoded.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame limit {0} exceeds the supported maximum")]
    Limit(usize),
    #[error("frame length {len} exceeds the limit {limit}")]
    TooLarge { len: usize, limit: usize },
    #[error("stream ended in the middle of a frame")]
    Truncated,
    #[error(transparent)]
    Stream(#[from] SessionError),
}

/// Binary messages with a four-byte big-endian length and a bounded payload.
#[derive(Debug)]
pub struct FramedStream {
    send: SendStream,
    recv: RecvStream,
    buffered: BytesMut,
    limit: usize,
}

impl FramedStream {
    #[must_use]
    pub fn new(send: SendStream, recv: RecvStream) -> Self {
        Self {
            send,
            recv,
            buffered: BytesMut::new(),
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
    pub async fn send(&mut self, frame: &[u8]) -> Result<(), FrameError> {
        let prefix = self.check_length(frame.len())?.to_be_bytes();
        let mut write = FrameWrite {
            stream: &mut self.send,
            complete: false,
        };
        write.stream.write_all(&prefix).await?;
        write.stream.write_all(frame).await?;
        write.complete = true;
        Ok(())
    }

    /// Receives one frame or None at a frame boundary followed by FIN. Safe to cancel and resume.
    ///
    /// # Errors
    /// Returns an error if the frame exceeds the limit, is truncated, or the stream cannot be read.
    pub async fn recv(&mut self) -> Result<Option<Bytes>, FrameError> {
        if !self.read_until(PREFIX_LEN).await? {
            return if self.buffered.is_empty() {
                Ok(None)
            } else {
                Err(FrameError::Truncated)
            };
        }
        let len = (&self.buffered[..PREFIX_LEN]).get_u32() as usize;
        self.check_length(len)?;
        if !self.read_until(PREFIX_LEN + len).await? {
            return Err(FrameError::Truncated);
        }
        self.buffered.advance(PREFIX_LEN);
        Ok(Some(self.buffered.split_to(len).freeze()))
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

    async fn read_until(&mut self, len: usize) -> Result<bool, SessionError> {
        while self.buffered.len() < len {
            let Some(chunk) = self.recv.read_chunk(len - self.buffered.len()).await? else {
                return Ok(false);
            };
            self.buffered.extend_from_slice(&chunk);
        }
        Ok(true)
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
