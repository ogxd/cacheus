use std::io::{self, ErrorKind, Read, Write};
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::OnceLock;
use bytes::{Bytes, BytesMut};
use gxhash::GxHasher;
use serde::{Serialize, Deserialize};
use serde_inline_default::serde_inline_default;
use crate::buffered_body::BufferedBody;
use crate::codec;
use crate::store::CacheStore;
use hyper::{Request, Response, StatusCode};

const FORMAT_VERSION: u8 = 1;
/// Payloads up to this size are combined with their HTTP/1.1 headers into one contiguous buffer
/// so they are written in a single syscall; larger payloads keep headers and body separate to avoid duplicating RAM.
const INLINE_WIRE_BODY_LIMIT: usize = 256 * 1024;

/// Cache configuration types
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub enum CacheConfig {
    InMemory {
        in_memory: MemoryCache,
    },
    Hybrid {
        hybrid: HybridCacheConfig,
    },
}

/// In-memory cache configuration
#[serde_inline_default]
#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct MemoryCache {
    pub name: String,

    #[serde_inline_default(128 * 1024 * 1024)]
    pub memory_size_bytes: usize,

    #[serde_inline_default(3600)]
    pub ttl_seconds: u64,

    #[serde_inline_default(true)]
    pub hash_path: bool,

    #[serde_inline_default(true)]
    pub hash_query: bool,

    #[serde_inline_default(true)]
    pub hash_body: bool,
}

#[serde_inline_default]
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HybridCacheConfig {
    pub name: String,

    pub path: String,

    #[serde_inline_default(128 * 1024 * 1024)]
    pub memory_size_bytes: usize,

    #[serde_inline_default(128 * 1024 * 1024)]
    pub disk_size_bytes: u64,

    #[serde_inline_default(3600)]
    pub ttl_seconds: u64,

    #[serde_inline_default(true)]
    pub hash_path: bool,

    #[serde_inline_default(true)]
    pub hash_query: bool,

    #[serde_inline_default(true)]
    pub hash_body: bool,
}

/// Pre-serialized HTTP/1.1 wire representation of a cached response.
#[derive(Debug)]
pub enum WireHttp1 {
    /// Status line + headers + CRLF + body in one contiguous slice (single `write` syscall).
    Contiguous(Bytes),
    /// Status line + headers + CRLF in `head`, followed by shared `body` (zero body duplication for large artifacts).
    Split { head: Bytes, body: Bytes },
}

#[derive(Debug)]
pub struct CachedResponse {
    pub insertion_epoch: u64,
    pub response: Response<BufferedBody>,
    wire_http1: OnceLock<Option<WireHttp1>>,
}

impl Clone for CachedResponse {
    fn clone(&self) -> Self {
        Self {
            insertion_epoch: self.insertion_epoch,
            response: self.response.clone(),
            wire_http1: OnceLock::new(),
        }
    }
}

impl CachedResponse {
    pub fn new(insertion_epoch: u64, response: Response<BufferedBody>) -> Self {
        Self {
            insertion_epoch,
            response,
            wire_http1: OnceLock::new(),
        }
    }

    /// Returns the cached HTTP/1.1 wire bytes, encoding them once on first use.
    /// Extra headers (e.g. from static `add_response_header` middlewares) are appended in order.
    #[inline]
    pub fn wire_http1(&self, extra_headers: &[(String, String)]) -> Option<&WireHttp1> {
        self.wire_http1
            .get_or_init(|| encode_wire_http1(&self.response, extra_headers))
            .as_ref()
    }

    pub fn encode(&self, writer: &mut impl Write) -> io::Result<()> {
        codec::write_u8(writer, FORMAT_VERSION)?;
        codec::write_u64(writer, self.insertion_epoch)?;
        codec::write_u16(writer, self.response.status().as_u16())?;
        codec::write_headers(writer, self.response.headers())?;
        self.response.body().encode(writer)
    }

    pub fn decode(reader: &mut impl Read) -> io::Result<CachedResponse> {
        let version = codec::read_u8(reader)?;
        if version != FORMAT_VERSION {
            return Err(io::Error::new(ErrorKind::InvalidData, format!("Unsupported format version {}", version)));
        }
        let insertion_epoch = codec::read_u64(reader)?;
        let status = StatusCode::from_u16(codec::read_u16(reader)?).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        let headers = codec::read_headers(reader)?;
        let body = BufferedBody::decode(reader)?;

        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(Self::new(insertion_epoch, response))
    }

    /// Approximate memory footprint of the entry, in bytes.
    pub fn size(&self) -> usize {
        let headers_size: usize = self.response.headers().iter().map(|(k, v)| k.as_str().len() + v.len()).sum();
        let trailers_size: usize = self.response.body().trailers().map_or(0, |t| t.iter().map(|(k, v)| k.as_str().len() + v.len()).sum());
        self.response.body().body_bytes().len() + headers_size + trailers_size
    }
}

pub fn encode_wire_http1(response: &Response<BufferedBody>, extra_headers: &[(String, String)]) -> Option<WireHttp1> {
    if response.body().trailers().is_some() {
        return None;
    }
    let status = response.status();
    let reason = status.canonical_reason().unwrap_or("");
    let body = response.body().as_bytes();
    let inline_body = body.len() <= INLINE_WIRE_BODY_LIMIT;

    let mut est = 64 + response.headers().len() * 48 + extra_headers.len() * 48;
    if inline_body {
        est += body.len();
    }
    let mut buf = BytesMut::with_capacity(est);

    // Status line
    buf.extend_from_slice(b"HTTP/1.1 ");
    let code = status.as_u16();
    buf.extend_from_slice(&[
        b'0' + (code / 100) as u8,
        b'0' + ((code / 10) % 10) as u8,
        b'0' + (code % 10) as u8,
    ]);
    buf.extend_from_slice(b" ");
    buf.extend_from_slice(reason.as_bytes());
    buf.extend_from_slice(b"\r\n");

    let mut has_content_length = false;
    for (name, value) in response.headers().iter() {
        let name_str = name.as_str();
        // Skip hop-by-hop framing headers; we always emit explicit Content-Length.
        if name_str.eq_ignore_ascii_case("transfer-encoding")
            || name_str.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        // Skip headers overridden by `extra_headers`.
        if extra_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name_str)) {
            continue;
        }
        if name_str.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        buf.extend_from_slice(name_str.as_bytes());
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }

    for (name, value) in extra_headers {
        if name.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }

    if !has_content_length {
        buf.extend_from_slice(b"content-length: ");
        let mut len_buf = [0u8; 20];
        let len_str = format_usize(body.len(), &mut len_buf);
        buf.extend_from_slice(len_str);
        buf.extend_from_slice(b"\r\n");
    }

    buf.extend_from_slice(b"\r\n");

    if inline_body {
        buf.extend_from_slice(body);
        Some(WireHttp1::Contiguous(buf.freeze()))
    } else {
        Some(WireHttp1::Split {
            head: buf.freeze(),
            body: body.clone(),
        })
    }
}

#[inline]
fn format_usize(mut n: usize, buf: &mut [u8; 20]) -> &[u8] {
    if n == 0 {
        buf[19] = b'0';
        return &buf[19..];
    }
    let mut i = 20;
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    &buf[i..]
}

impl CacheConfig {
    #[inline]
    pub fn hash_path(&self) -> bool {
        match self {
            CacheConfig::InMemory { in_memory } => in_memory.hash_path,
            CacheConfig::Hybrid { hybrid } => hybrid.hash_path,
        }
    }

    #[inline]
    pub fn hash_query(&self) -> bool {
        match self {
            CacheConfig::InMemory { in_memory } => in_memory.hash_query,
            CacheConfig::Hybrid { hybrid } => hybrid.hash_query,
        }
    }

    #[inline]
    pub fn hash_body(&self) -> bool {
        match self {
            CacheConfig::InMemory { in_memory } => in_memory.hash_body,
            CacheConfig::Hybrid { hybrid } => hybrid.hash_body,
        }
    }

    /// Create a cache key directly from zero-copy path/query slices (when `hash_body` is false).
    #[inline]
    pub fn create_key_from_parts(&self, path: &str, query: Option<&str>) -> u128 {
        let mut hasher = GxHasher::with_seed(123);
        if self.hash_path() {
            path.hash(&mut hasher);
        }
        if self.hash_query() {
            if let Some(q) = query {
                q.hash(&mut hasher);
            }
        }
        hasher.finish_u128()
    }

    /// Create a cache key from a request
    #[inline]
    pub fn create_key(&self, request: &Request<BufferedBody>) -> u128 {
        let mut hasher = GxHasher::with_seed(123);
        if self.hash_path() {
            request.uri().path().hash(&mut hasher);
        }
        if self.hash_query() {
            if let Some(query) = request.uri().query() {
                query.hash(&mut hasher);
            }
        }
        if self.hash_body() {
            request.body().hash(&mut hasher);
        }
        hasher.finish_u128()
    }

    #[inline]
    pub fn ttl_seconds(&self) -> u64 {
        match self {
            CacheConfig::InMemory { in_memory } => in_memory.ttl_seconds,
            CacheConfig::Hybrid { hybrid } => hybrid.ttl_seconds,
        }
    }

    /// Add cache to the provided cache map
    pub fn add_cache(&self, caches: &mut HashMap<String, (CacheConfig, CacheStore)>) {
        match self {
            CacheConfig::InMemory { in_memory } => {
                let store = CacheStore::in_memory(&in_memory.name, in_memory.memory_size_bytes);
                caches.insert(in_memory.name.clone(), (self.clone(), store));
            },
            CacheConfig::Hybrid { hybrid: hybrid_config } => {
                let store = CacheStore::hybrid(
                    &hybrid_config.name,
                    hybrid_config.memory_size_bytes,
                    &hybrid_config.path,
                    hybrid_config.disk_size_bytes,
                );
                caches.insert(hybrid_config.name.clone(), (self.clone(), store));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::{Response, header::{HeaderName, HeaderValue}};

    fn cached_response() -> CachedResponse {
        let response = Response::builder()
            .status(200)
            .header(HeaderName::from_static("content-type"), HeaderValue::from_static("application/json"))
            .header(HeaderName::from_static("set-cookie"), HeaderValue::from_static("a=1"))
            .header(HeaderName::from_static("set-cookie"), HeaderValue::from_static("b=2"))
            .body(BufferedBody::from_body(b"{\"key\":\"value\"}"))
            .unwrap();
        CachedResponse::new(1700000000, response)
    }

    #[test]
    fn encode_decode_roundtrip() {
        let cached = cached_response();

        let mut encoded = Vec::new();
        cached.encode(&mut encoded).unwrap();
        let decoded = CachedResponse::decode(&mut encoded.as_slice()).unwrap();

        assert_eq!(decoded.insertion_epoch, cached.insertion_epoch);
        assert_eq!(decoded.response.status(), cached.response.status());
        assert_eq!(decoded.response.headers(), cached.response.headers());
        assert_eq!(decoded.response.body().body_bytes(), cached.response.body().body_bytes());
    }

    #[test]
    fn decode_rejects_unknown_format_version() {
        let mut encoded = Vec::new();
        cached_response().encode(&mut encoded).unwrap();
        encoded[0] = FORMAT_VERSION + 1;

        assert_eq!(CachedResponse::decode(&mut encoded.as_slice()).unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn fast_key_matches_request_key() {
        let config = CacheConfig::InMemory {
            in_memory: MemoryCache {
                name: "test".to_string(),
                hash_path: true,
                hash_query: true,
                hash_body: false,
                ..Default::default()
            },
        };
        for raw in ["/", "/hello", "/a/b?c=1&d=2", "/a?"] {
            let req = Request::builder().uri(raw).body(BufferedBody::default()).unwrap();
            let (path, query) = match raw.split_once('?') {
                Some((p, q)) => (p, Some(q)),
                None => (raw, None),
            };
            assert_eq!(config.create_key_from_parts(path, query), config.create_key(&req), "mismatch for {raw}");
        }
    }
}
