use std::convert::Infallible;
use std::hash::Hash;
use std::io::{self, Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Buf, BytesMut};
use futures::Future;
use hyper::body::{Body, Frame};
use hyper::HeaderMap;
use pin_project_lite::pin_project;

use crate::codec;

pin_project! {
    /// Future that resolves into a [`Collected`].
    ///
    /// [`Collected`]: crate::Collected
    pub struct BufferBody<T>
    where
        T: Body,
        T: ?Sized,
    {
        pub(crate) collected: Option<BufferedBody>,
        #[pin]
        pub(crate) body: T,
    }
}

impl<T: Body + ?Sized> Future for BufferBody<T>
{
    type Output = Result<BufferedBody, T::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> std::task::Poll<Self::Output>
    {
        let mut me = self.project();

        loop {
            trace!("Polling...");

            let frame = futures_core::ready!(me.body.as_mut().poll_frame(cx));

            let frame = if let Some(frame) = frame {
                frame?
            } else {
                return Poll::Ready(Ok(me.collected.take().expect("polled after complete")));
            };

            me.collected.as_mut().unwrap().push_frame(frame);
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct BufferedBody
{
    bufs: BytesMut,
    trailers: Option<HeaderMap>,
}

impl BufferedBody {
    /// Returns a read-only view of the raw buffered body bytes.
    pub fn body_bytes(&self) -> &[u8] {
        self.bufs.as_ref()
    }

    pub fn encode(&self, writer: &mut impl Write) -> io::Result<()> {
        codec::write_bytes(writer, self.bufs.as_ref())?;
        match &self.trailers {
            Some(trailers) => {
                codec::write_u8(writer, 1)?;
                codec::write_headers(writer, trailers)
            }
            None => codec::write_u8(writer, 0),
        }
    }

    pub fn decode(reader: &mut impl Read) -> io::Result<Self> {
        let bufs = BytesMut::from(codec::read_bytes(reader)?.as_slice());
        let trailers = match codec::read_u8(reader)? {
            0 => None,
            _ => Some(codec::read_headers(reader)?),
        };
        Ok(BufferedBody { bufs, trailers })
    }
}

impl BufferedBody
{
    pub fn replace_strings(&mut self, find: &String, replacement: &String) -> usize
    {
        let mut body_utf8: String = String::from_utf8(self.bufs.to_vec() /* we could avoid a copy here */).unwrap();

        body_utf8 = body_utf8.replace(find, replacement);

        self.bufs = BytesMut::from(body_utf8.as_bytes());

        return self.bufs.len();
    }

    /// If there is a trailers frame buffered, returns a reference to it.
    /// Returns `None` if the body contained no trailers.
    pub fn trailers(&self) -> Option<&HeaderMap>
    {
        self.trailers.as_ref()
    }

    pub(crate) fn push_frame<B>(&mut self, frame: Frame<B>)
    where
        B: Buf,
    {
        let frame = match frame.into_data() {
            Ok(mut data) => {
                // Only push this frame if it has some data in it, to avoid crashing on
                // `BufList::push`.
                while data.has_remaining() {
                    // Append the data to the buffer.
                    self.bufs.extend(data.chunk());
                    data.advance(data.remaining());
                }
                return;
            }
            Err(frame) => frame,
        };

        if let Ok(trailers) = frame.into_trailers() {
            if let Some(current) = &mut self.trailers {
                current.extend(trailers);
            } else {
                self.trailers = Some(trailers);
            }
        };
    }

    pub fn collect_buffered<T>(body: T) -> BufferBody<T>
    where
        T: Body,
        T: Sized,
    {
        BufferBody {
            body: body,
            collected: Some(BufferedBody::default()),
        }
    }

    pub fn from_body(b: &[u8]) -> BufferedBody
    {
        // Issue lies here
        let mut bufs = BytesMut::new();
        bufs.extend(b);
        BufferedBody { bufs, trailers: None }
    }
}

impl Body for BufferedBody
{
    type Data = BytesMut;
    type Error = Infallible;

    fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>)
        -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>>
    {
        let frame = if self.bufs.len() > 0
        /* Shall we skip this frame if body is empty? */
        {
            let frame = Frame::data(self.bufs.to_owned());
            self.bufs.clear();
            frame
        } else if let Some(trailers) = self.trailers.take() {
            Frame::trailers(trailers)
        } else {
            return Poll::Ready(None);
        };

        Poll::Ready(Some(Ok(frame)))
    }
}

impl Hash for BufferedBody
{
    fn hash<H: std::hash::Hasher>(&self, state: &mut H)
    {
        self.bufs.hash(state);
        //self.trailers.hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use hyper::header::{HeaderName, HeaderValue};

    #[test]
    fn encode_decode_roundtrip() {
        let mut trailers = HeaderMap::new();
        trailers.insert(HeaderName::from_static("grpc-status"), HeaderValue::from_static("0"));
        let body = BufferedBody {
            bufs: BytesMut::from(&b"hello world"[..]),
            trailers: Some(trailers),
        };

        let mut encoded = Vec::new();
        body.encode(&mut encoded).unwrap();
        let decoded = BufferedBody::decode(&mut encoded.as_slice()).unwrap();

        assert_eq!(decoded.body_bytes(), b"hello world");
        assert_eq!(decoded.trailers(), body.trailers());
    }

    #[test]
    fn decode_fails_on_truncated_input() {
        let body = BufferedBody::from_body(b"hello world");
        let mut encoded = Vec::new();
        body.encode(&mut encoded).unwrap();

        assert!(BufferedBody::decode(&mut &encoded[..encoded.len() - 4]).is_err());
    }
}
