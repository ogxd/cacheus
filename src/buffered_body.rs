use std::convert::Infallible;
use std::hash::Hash;
use std::io::{self, Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes, BytesMut};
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
        pub(crate) bufs: BytesMut,
        pub(crate) trailers: Option<HeaderMap>,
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
                return Poll::Ready(Ok(BufferedBody { bufs: me.bufs.split().freeze(), trailers: me.trailers.take() }));
            };

            push_frame(me.bufs, me.trailers, frame);
        }
    }
}

/// Buffered HTTP body; a clone shares the bytes instead of copying them.
#[derive(Debug, Default, Clone)]
pub struct BufferedBody
{
    bufs: Bytes,
    trailers: Option<HeaderMap>,
}

fn push_frame<B: Buf>(bufs: &mut BytesMut, trailers: &mut Option<HeaderMap>, frame: Frame<B>)
{
    let frame = match frame.into_data() {
        Ok(mut data) => {
            while data.has_remaining() {
                bufs.extend(data.chunk());
                data.advance(data.remaining());
            }
            return;
        }
        Err(frame) => frame,
    };

    if let Ok(new_trailers) = frame.into_trailers() {
        if let Some(current) = trailers {
            current.extend(new_trailers);
        } else {
            *trailers = Some(new_trailers);
        }
    };
}

impl BufferedBody {
    /// Returns a read-only view of the raw buffered body bytes.
    #[inline]
    pub fn body_bytes(&self) -> &[u8] {
        self.bufs.as_ref()
    }

    /// Returns a reference to the underlying shared `Bytes`.
    #[inline]
    pub fn as_bytes(&self) -> &Bytes {
        &self.bufs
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
        let bufs = Bytes::from(codec::read_bytes(reader)?);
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
        let mut body_utf8: String = String::from_utf8(self.bufs.to_vec()).unwrap();

        body_utf8 = body_utf8.replace(find, replacement);

        self.bufs = Bytes::from(body_utf8.into_bytes());

        return self.bufs.len();
    }

    /// If there is a trailers frame buffered, returns a reference to it.
    /// Returns `None` if the body contained no trailers.
    pub fn trailers(&self) -> Option<&HeaderMap>
    {
        self.trailers.as_ref()
    }

    pub fn collect_buffered<T>(body: T) -> BufferBody<T>
    where
        T: Body,
        T: Sized,
    {
        BufferBody {
            body: body,
            bufs: BytesMut::new(),
            trailers: None,
        }
    }

    pub fn from_body(b: &[u8]) -> BufferedBody
    {
        BufferedBody { bufs: Bytes::copy_from_slice(b), trailers: None }
    }

    /// Takes the bytes without copying them.
    pub fn from_bytes(bufs: Bytes) -> BufferedBody
    {
        BufferedBody { bufs, trailers: None }
    }
}

impl Body for BufferedBody
{
    type Data = Bytes;
    type Error = Infallible;

    #[inline]
    fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>)
        -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>>
    {
        let frame = if !self.bufs.is_empty() {
            Frame::data(std::mem::take(&mut self.bufs))
        } else if let Some(trailers) = self.trailers.take() {
            Frame::trailers(trailers)
        } else {
            return Poll::Ready(None);
        };

        Poll::Ready(Some(Ok(frame)))
    }

    #[inline]
    fn is_end_stream(&self) -> bool
    {
        self.bufs.is_empty() && self.trailers.is_none()
    }

    #[inline]
    fn size_hint(&self) -> hyper::body::SizeHint
    {
        if self.trailers.is_none() {
            hyper::body::SizeHint::with_exact(self.bufs.len() as u64)
        } else {
            hyper::body::SizeHint::default()
        }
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
    use hyper::header::{HeaderName, HeaderValue};

    #[test]
    fn encode_decode_roundtrip() {
        let mut trailers = HeaderMap::new();
        trailers.insert(HeaderName::from_static("grpc-status"), HeaderValue::from_static("0"));
        let body = BufferedBody {
            bufs: Bytes::from_static(b"hello world"),
            trailers: Some(trailers),
        };

        let mut encoded = Vec::new();
        body.encode(&mut encoded).unwrap();
        let decoded = BufferedBody::decode(&mut encoded.as_slice()).unwrap();

        assert_eq!(decoded.body_bytes(), b"hello world");
        assert_eq!(decoded.trailers(), body.trailers());
    }

    #[test]
    fn clone_shares_the_bytes() {
        let body = BufferedBody::from_body(&[7u8; 4096]);
        let copy = body.clone();

        assert_eq!(copy.body_bytes().as_ptr(), body.body_bytes().as_ptr());
    }

    #[test]
    fn from_bytes_does_not_copy() {
        let bytes = Bytes::from(vec![7u8; 4096]);
        let shared = bytes.as_ptr();

        assert_eq!(BufferedBody::from_bytes(bytes).body_bytes().as_ptr(), shared);
    }

    #[tokio::test]
    async fn collected_body_is_served_once_without_copy() {
        let collected = BufferedBody::collect_buffered(BufferedBody::from_body(b"hello world")).await.unwrap();
        let shared = collected.body_bytes().as_ptr();
        let mut served = collected.clone();

        let frame = std::future::poll_fn(|cx| Pin::new(&mut served).poll_frame(cx)).await.unwrap().unwrap();

        assert_eq!(frame.into_data().unwrap().as_ptr(), shared);
        assert!(std::future::poll_fn(|cx| Pin::new(&mut served).poll_frame(cx)).await.is_none());
    }

    #[test]
    fn decode_fails_on_truncated_input() {
        let body = BufferedBody::from_body(b"hello world");
        let mut encoded = Vec::new();
        body.encode(&mut encoded).unwrap();

        assert!(BufferedBody::decode(&mut &encoded[..encoded.len() - 4]).is_err());
    }
}
