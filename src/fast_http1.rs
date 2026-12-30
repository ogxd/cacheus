use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::{Buf, Bytes};
use hyper::header::{HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Uri};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

use crate::buffered_body::BufferedBody;
use crate::clock;
use crate::config::cache::{encode_wire_http1, CacheConfig, WireHttp1};
use crate::config::conditions::Condition;
use crate::config::middleware::MiddlewareEnum;
use crate::variables;
use crate::CacheusServer;

const READ_BUF_SIZE: usize = 8192;
const MAX_HEADERS: usize = 32;

/// Pre-analyzed plan allowing eligible HTTP/1.1 cache hits to be served directly from
/// pre-serialized wire bytes with zero per-request heap allocations.
pub struct FastHttp1Plan {
    cache_name: String,
    cache_config: CacheConfig,
    cache_when: Option<Condition>,
    block_conditions: Vec<Option<Condition>>,
    extra_headers: Vec<(String, String)>,
}

impl FastHttp1Plan {
    pub fn build(server: &CacheusServer) -> Option<Self> {
        if server.configuration.http2_only {
            return None;
        }
        let min_level = log::LevelFilter::from_str(&server.configuration.minimum_log_level)
            .unwrap_or(log::LevelFilter::Info);

        let mut block_conditions = Vec::new();
        let mut extra_headers = Vec::new();

        for middleware in &server.configuration.middlewares {
            match middleware {
                MiddlewareEnum::Block { block_request } => {
                    block_conditions.push(block_request.when.clone());
                }
                MiddlewareEnum::Log { log } => {
                    let level = std::str::FromStr::from_str(log.level.as_str()).unwrap_or(log::Level::Info);
                    if level <= min_level {
                        // Active logging needs full per-request rendering.
                        return None;
                    }
                }
                MiddlewareEnum::AddHeader { add_response_header } => {
                    if add_response_header.when.is_some() {
                        return None;
                    }
                    let rendered = variables::render_static_hit(&add_response_header.value)?;
                    extra_headers.push((add_response_header.name.clone(), rendered));
                }
                MiddlewareEnum::Cache { use_cache } => {
                    let (cache_config, _) = server.caches.get(&use_cache.cache_name)?;
                    if cache_config.hash_body() {
                        return None;
                    }
                    // Response middlewares unwind in reverse order.
                    extra_headers.reverse();
                    return Some(Self {
                        cache_name: use_cache.cache_name.clone(),
                        cache_config: cache_config.clone(),
                        cache_when: use_cache.when.clone(),
                        block_conditions,
                        extra_headers,
                    });
                }
                MiddlewareEnum::Forward { .. } | MiddlewareEnum::ReplaceResponseBody { .. } => {
                    return None;
                }
            }
        }
        None
    }
}

use std::str::FromStr;

struct PrefixedIo {
    prefix: Bytes,
    stream: TcpStream,
}

impl AsyncRead for PrefixedIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let n = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..n]);
            self.prefix.advance(n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }
}

#[inline]
async fn write_bytes_fast(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    let mut written = 0;
    match stream.try_write(data) {
        Ok(n) if n == data.len() => return Ok(()),
        Ok(n) => written = n,
        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    stream.write_all(&data[written..]).await
}

async fn write_wire(stream: &mut TcpStream, wire: &WireHttp1) -> io::Result<()> {
    match wire {
        WireHttp1::Contiguous(bytes) => write_bytes_fast(stream, bytes).await,
        WireHttp1::Split { head, body } => {
            let slices = [IoSlice::new(head), IoSlice::new(body)];
            match stream.try_write_vectored(&slices) {
                Ok(n) if n == head.len() + body.len() => return Ok(()),
                Ok(n) if n < head.len() => {
                    stream.write_all(&head[n..]).await?;
                    return stream.write_all(body).await;
                }
                Ok(n) => {
                    return stream.write_all(&body[n - head.len()..]).await;
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            stream.write_all(head).await?;
            stream.write_all(body).await
        }
    }
}

async fn fallback_to_hyper(server: Arc<CacheusServer>, prefix: Bytes, stream: TcpStream) {
    let io = TokioIo::new(PrefixedIo { prefix, stream });
    let server_for_metrics = server.clone();
    if let Err(err) = http1::Builder::new()
        .serve_connection(
            io,
            service_fn(move |req| CacheusServer::call_async(server.clone(), req)),
        )
        .await
    {
        server_for_metrics.metrics.connection_reset.inc();
        warn!("Error serving connection: {:?}", err);
    }
}

pub async fn serve_connection(server: Arc<CacheusServer>, plan: Arc<FastHttp1Plan>, mut stream: TcpStream) {
    let Some((_, store)) = server.caches.get(&plan.cache_name) else {
        fallback_to_hyper(server, Bytes::new(), stream).await;
        return;
    };
    let ttl_seconds = plan.cache_config.ttl_seconds();

    let mut buf = [0u8; READ_BUF_SIZE];
    let mut filled = 0usize;

    // Thread/connection-local metric accumulators to avoid cross-core atomic contention.
    let local_duration = server.metrics.local_hit_duration();
    let local_hit_200 = server.metrics.local_hit_200();
    let mut pending_metrics: u32 = 0;

    // Single-slot versioned L0 cache to avoid RwLock + HashMap + Arc refcount bouncing on hot keys.
    let mut l0_key: u128 = 0;
    let mut l0_version: u64 = 0;
    let mut l0_entry: Option<Arc<crate::config::cache::CachedResponse>> = None;

    loop {
        if filled == 0 {
            match stream.try_read(&mut buf) {
                Ok(0) => break,
                Ok(n) => filled = n,
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if pending_metrics > 0 {
                        local_duration.flush();
                        local_hit_200.flush();
                        pending_metrics = 0;
                    }
                    match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => filled = n,
                        Err(_) => {
                            server.metrics.connection_reset.inc();
                            break;
                        }
                    }
                }
                Err(_) => {
                    server.metrics.connection_reset.inc();
                    break;
                }
            }
        }

        let mut offset = 0usize;
        while offset < filled {
            let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut parsed = httparse::Request::new(&mut headers);
            match parsed.parse(&buf[offset..filled]) {
                Ok(httparse::Status::Partial) => {
                    break;
                }
                Err(_) => {
                    local_duration.flush();
                    local_hit_200.flush();
                    let prefix = Bytes::copy_from_slice(&buf[offset..filled]);
                    fallback_to_hyper(server, prefix, stream).await;
                    return;
                }
                Ok(httparse::Status::Complete(req_len)) => {
                    if parsed.version != Some(1) || parsed.method == Some("HEAD") {
                        local_duration.flush();
                        local_hit_200.flush();
                        let prefix = Bytes::copy_from_slice(&buf[offset..filled]);
                        fallback_to_hyper(server, prefix, stream).await;
                        return;
                    }

                    // Inspect framing/upgrade headers in a single pass with first-byte dispatch.
                    let mut needs_hyper = false;
                    let mut close_after = false;
                    for h in parsed.headers.iter() {
                        match h.name.as_bytes().first().map(|b| b | 0x20) {
                            Some(b'c') => {
                                if h.name.eq_ignore_ascii_case("content-length") {
                                    if h.value != b"0" {
                                        needs_hyper = true;
                                        break;
                                    }
                                } else if h.name.eq_ignore_ascii_case("connection")
                                    && contains_ascii_ignore_case(h.value, b"close")
                                {
                                    close_after = true;
                                }
                            }
                            Some(b't') if h.name.eq_ignore_ascii_case("transfer-encoding") => {
                                needs_hyper = true;
                                break;
                            }
                            Some(b'u') if h.name.eq_ignore_ascii_case("upgrade") => {
                                needs_hyper = true;
                                break;
                            }
                            Some(b'e') if h.name.eq_ignore_ascii_case("expect") => {
                                needs_hyper = true;
                                break;
                            }
                            _ => {}
                        }
                    }

                    if needs_hyper {
                        local_duration.flush();
                        local_hit_200.flush();
                        let prefix = Bytes::copy_from_slice(&buf[offset..filled]);
                        fallback_to_hyper(server, prefix, stream).await;
                        return;
                    }

                    let started = Instant::now();
                    let raw_path = parsed.path.unwrap_or("/");
                    let method_str = parsed.method.unwrap_or("");

                    // Try zero-allocation cache hit path for GET origin-form requests.
                    if method_str == "GET" && raw_path.starts_with('/') && !close_after {
                        let blocked = plan.block_conditions.iter().any(|cond| {
                            cond.as_ref().is_none_or(|c| c.evaluate_raw(raw_path, parsed.headers))
                        });
                        if !blocked
                            && plan.cache_when.as_ref().is_none_or(|c| c.evaluate_raw(raw_path, parsed.headers))
                        {
                            let (path, query) = match raw_path.split_once('?') {
                                Some((p, q)) => (p, Some(q)),
                                None => (raw_path, None),
                            };
                            let key = plan.cache_config.create_key_from_parts(path, query);
                            let store_ver = store.version();
                            if !(l0_entry.is_some() && l0_key == key && l0_version == store_ver) {
                                l0_entry = store.get_memory(key);
                                l0_key = key;
                                l0_version = store_ver;
                            }
                            if let Some(entry) = l0_entry.as_ref() {
                                if clock::now_epoch_secs().saturating_sub(entry.insertion_epoch) <= ttl_seconds {
                                    if let Some(wire) = entry.wire_http1(&plan.extra_headers) {
                                        offset += req_len;
                                        if write_wire(&mut stream, wire).await.is_err() {
                                            server.metrics.connection_reset.inc();
                                            local_duration.flush();
                                            local_hit_200.flush();
                                            return;
                                        }
                                        local_duration.observe(started.elapsed().as_secs_f64());
                                        let code = entry.response.status().as_u16();
                                        if code == 200 {
                                            local_hit_200.inc();
                                        } else {
                                            server.metrics.inc_hit_non_200(code);
                                        }
                                        pending_metrics += 1;
                                        if pending_metrics >= 64 {
                                            local_duration.flush();
                                            local_hit_200.flush();
                                            pending_metrics = 0;
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }

                    // Cache miss, stale entry, blocked request, or non-GET without body:
                    // run the full middleware pipeline while keeping this connection on the fast loop.
                    let Ok(hyper_req) = build_buffered_request(method_str, raw_path, parsed.headers) else {
                        local_duration.flush();
                        local_hit_200.flush();
                        let prefix = Bytes::copy_from_slice(&buf[offset..filled]);
                        fallback_to_hyper(server, prefix, stream).await;
                        return;
                    };
                    offset += req_len;

                    match CacheusServer::call_buffered(&server, hyper_req).await {
                        Ok(response) => {
                            let Some(wire) = encode_wire_http1(&response, &[]) else {
                                local_duration.flush();
                                local_hit_200.flush();
                                return;
                            };
                            if write_wire(&mut stream, &wire).await.is_err() {
                                server.metrics.connection_reset.inc();
                                local_duration.flush();
                                local_hit_200.flush();
                                return;
                            }
                            if close_after {
                                local_duration.flush();
                                local_hit_200.flush();
                                return;
                            }
                        }
                        Err(_) => {
                            let _ = write_bytes_fast(
                                &mut stream,
                                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                            )
                            .await;
                            local_duration.flush();
                            local_hit_200.flush();
                            return;
                        }
                    }
                }
            }
        }

        // Compact remaining partial request bytes to the front of the buffer.
        if offset == filled {
            filled = 0;
        } else if offset > 0 {
            buf.copy_within(offset..filled, 0);
            filled -= offset;
        }

        if filled > 0 {
            if filled == buf.len() {
                local_duration.flush();
                local_hit_200.flush();
                let prefix = Bytes::copy_from_slice(&buf[..filled]);
                fallback_to_hyper(server, prefix, stream).await;
                return;
            }
            match stream.read(&mut buf[filled..]).await {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => {
                    server.metrics.connection_reset.inc();
                    break;
                }
            }
        }
    }

    local_duration.flush();
    local_hit_200.flush();
}

fn build_buffered_request(
    method: &str,
    path: &str,
    headers: &[httparse::Header<'_>],
) -> Result<Request<BufferedBody>, ()> {
    let method = Method::from_bytes(method.as_bytes()).map_err(|_| ())?;
    let uri = Uri::from_str(path).map_err(|_| ())?;
    let mut builder = Request::builder().method(method).uri(uri);
    let hmap = builder.headers_mut().ok_or(())?;
    for h in headers {
        let name = HeaderName::from_bytes(h.name.as_bytes()).map_err(|_| ())?;
        let val = HeaderValue::from_bytes(h.value).map_err(|_| ())?;
        hmap.append(name, val);
    }
    builder.body(BufferedBody::default()).map_err(|_| ())
}

#[inline]
fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::config::Configuration;
    use crate::metrics::Metrics;

    async fn spawn_echo_upstream() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = calls.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let c = calls_bg.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    c.fetch_add(1, Ordering::SeqCst);
                    let resp = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 11\r\nconnection: close\r\n\r\nHello World";
                    let _ = s.write_all(resp).await;
                });
            }
        });
        (addr, calls)
    }

    async fn spawn_fast_server(upstream_addr: &str) -> (String, Arc<CacheusServer>) {
        let yaml = format!(
            "minimum_log_level: warn
middlewares:
  - add_response_header:
      name: x-cache-status
      value: '$cache_status'
  - block_request:
      status_code: 403
      when:
        path_contains: '*forbidden*'
  - use_cache:
      cache_name: cache
      when:
        status_code_is: 200
  - forward_request:
      target_host: {upstream_addr}
caches:
  - in_memory:
      name: cache
      ttl_seconds: 60
      hash_body: false
"
        );
        let mut configuration: Configuration = serde_yaml::from_str(&yaml).unwrap();
        for mw in &mut configuration.middlewares {
            mw.init().await;
        }
        let mut caches = HashMap::new();
        for c in &configuration.caches {
            c.add_cache(&mut caches);
        }
        let server = Arc::new(CacheusServer {
            configuration,
            caches: Arc::new(caches),
            metrics: Metrics::new(),
        });
        let plan = Arc::new(FastHttp1Plan::build(&server).expect("fast plan should be built"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let srv = server.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let s = srv.clone();
                let p = plan.clone();
                tokio::spawn(async move {
                    serve_connection(s, p, stream).await;
                });
            }
        });
        (addr, server)
    }

    async fn read_one_response(stream: &mut TcpStream) -> String {
        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    #[tokio::test]
    async fn fast_http1_serves_miss_then_hit_with_header_and_blocks_and_falls_back_on_post() {
        let (upstream_addr, calls) = spawn_echo_upstream().await;
        let (proxy_addr, _server) = spawn_fast_server(&upstream_addr).await;

        let mut conn = TcpStream::connect(&proxy_addr).await.unwrap();

        // 1. First GET -> miss (forwarded to upstream)
        conn.write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let r1 = read_one_response(&mut conn).await;
        assert!(r1.starts_with("HTTP/1.1 200 OK\r\n"), "r1={r1}");
        assert!(r1.to_ascii_lowercase().contains("x-cache-status: miss\r\n"), "r1={r1}");
        assert!(r1.ends_with("Hello World"), "r1={r1}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 2. Second GET on the SAME connection -> fast-path wire hit
        conn.write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let r2 = read_one_response(&mut conn).await;
        assert!(r2.starts_with("HTTP/1.1 200 OK\r\n"), "r2={r2}");
        assert!(r2.to_ascii_lowercase().contains("x-cache-status: hit\r\n"), "r2={r2}");
        assert!(r2.ends_with("Hello World"), "r2={r2}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 3. Blocked path -> 403
        conn.write_all(b"GET /forbidden HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let r3 = read_one_response(&mut conn).await;
        assert!(r3.starts_with("HTTP/1.1 403 Forbidden\r\n"), "r3={r3}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 4. POST with body -> seamless fallback to Hyper
        conn.write_all(b"POST /post HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nping").await.unwrap();
        let r4 = read_one_response(&mut conn).await;
        assert!(r4.starts_with("HTTP/1.1 200 OK\r\n"), "r4={r4}");
        assert!(r4.ends_with("Hello World"), "r4={r4}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
