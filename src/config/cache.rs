use std::io::{self, ErrorKind, Read, Write};
use std::collections::HashMap;
use std::hash::Hash;
use gxhash::GxHasher;
use serde::{Serialize, Deserialize};
use serde_inline_default::serde_inline_default;
use crate::buffered_body::BufferedBody;
use crate::codec;
use crate::store::CacheStore;
use hyper::{Request, Response, StatusCode};

const FORMAT_VERSION: u8 = 1;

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

#[derive(Debug, Clone)]
pub struct CachedResponse {
    pub insertion_epoch: u64,
    pub response: Response<BufferedBody>,
}

impl CachedResponse {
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
        Ok(Self { insertion_epoch, response })
    }

    /// Approximate memory footprint of the entry, in bytes.
    pub fn size(&self) -> usize {
        let headers_size: usize = self.response.headers().iter().map(|(k, v)| k.as_str().len() + v.len()).sum();
        let trailers_size: usize = self.response.body().trailers().map_or(0, |t| t.iter().map(|(k, v)| k.as_str().len() + v.len()).sum());
        self.response.body().body_bytes().len() + headers_size + trailers_size
    }
}

impl CacheConfig {
    /// Create a cache key from a request
    pub fn create_key(&self, request: &Request<BufferedBody>) -> u128 {
        match self {
            CacheConfig::InMemory { in_memory } => {
                let mut hasher = GxHasher::with_seed(123);
                // Different path/query means different key
                if in_memory.hash_path {
                    request.uri().path().hash(&mut hasher);
                }
                if in_memory.hash_query {
                    if let Some(query) = request.uri().query() {
                        query.hash(&mut hasher);
                    }
                }
                if in_memory.hash_body {
                    request.body().hash(&mut hasher);
                }
                hasher.finish_u128()
            },
            CacheConfig::Hybrid { hybrid: hybrid_config } => {
                let mut hasher = GxHasher::with_seed(123);
                // Different path/query means different key
                if hybrid_config.hash_path {
                    request.uri().path().hash(&mut hasher);
                }
                if hybrid_config.hash_query {
                    if let Some(query) = request.uri().query() {
                        query.hash(&mut hasher);
                    }
                }
                if hybrid_config.hash_body {
                    request.body().hash(&mut hasher);
                }
                hasher.finish_u128()
            }
        }
    }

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
        CachedResponse { insertion_epoch: 1700000000, response }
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
}
