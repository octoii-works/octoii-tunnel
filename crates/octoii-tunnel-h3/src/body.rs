use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes};
use h3::error::StreamError;
use http_body::Frame;

pub(crate) type Receive = h3::server::RequestStream<iroh_h3::RecvStream, Bytes>;

/// A streaming HTTP/3 request body with backpressure from the service.
pub struct Body {
    stream: Option<Receive>,
    data_finished: bool,
}

impl Body {
    pub(crate) fn streaming(stream: Receive) -> Self {
        Self {
            stream: Some(stream),
            data_finished: false,
        }
    }

    pub(crate) fn empty() -> Self {
        Self {
            stream: None,
            data_finished: true,
        }
    }
}

impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Body")
            .field("ended", &self.stream.is_none())
            .finish_non_exhaustive()
    }
}

impl http_body::Body for Body {
    type Data = Bytes;
    type Error = StreamError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, StreamError>>> {
        let body = self.get_mut();
        let Some(stream) = body.stream.as_mut() else {
            return Poll::Ready(None);
        };
        if !body.data_finished {
            match ready!(stream.poll_recv_data(cx)) {
                Ok(Some(mut data)) => return Poll::Ready(Some(Ok(Frame::data(data.copy_to_bytes(data.remaining()))))),
                Ok(None) => body.data_finished = true,
                Err(error) => {
                    body.stream = None;
                    return Poll::Ready(Some(Err(error)));
                }
            }
        }
        let trailers = ready!(stream.poll_recv_trailers(cx));
        body.stream = None;
        Poll::Ready(trailers.map(|trailers| trailers.map(Frame::trailers)).transpose())
    }

    fn is_end_stream(&self) -> bool {
        self.stream.is_none()
    }
}
