#[macro_use]
extern crate log;

mod buffered_body;
mod cache_status;
mod clock;
mod codec;
// mod caches;
mod collections;
// pub mod config;
pub mod config;
mod executor;
mod fast_http1;
mod metrics;
mod store;
mod variables;
// mod server;

use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;

// pub use caches::*;
pub use collections::*;
pub use config::{Configuration, MiddlewareEnum};
use buffered_body::BufferedBody;
use executor::TokioExecutor;
use futures::join;
use hyper::body::{Body, Incoming};
use hyper::server::conn::{http1, http2};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use log::LevelFilter;
use serde::de::StdError;
use metrics::Metrics;
use simplelog::{ColorChoice, CombinedLogger, Config, TermLogger, TerminalMode};
use tokio::net::TcpListener;
use crate::config::CacheConfig;
use store::CacheStore;

pub struct CacheusServer
{
    configuration: Configuration,
    caches: Arc<HashMap<String, (CacheConfig, CacheStore)>>,
    metrics: Metrics,
}

impl CacheusServer
{
    pub async fn start_from_config_str(config_str: &str)
    {
        let configuration: Configuration =
            serde_yaml::from_str::<Configuration>(config_str).expect("Could not parse configuration file");
        CacheusServer::start(configuration).await.unwrap();
    }

    pub async fn start_from_config_file(config_file: &str)
    {
        let contents = std::fs::read_to_string(config_file).expect("Could not find configuration file");
        let configuration: Configuration =
            serde_yaml::from_str::<Configuration>(&contents).expect("Could not parse configuration file");
        CacheusServer::start(configuration).await.unwrap();
    }

    pub async fn start(configuration: Configuration) -> Result<(), std::io::Error>
    {
        CombinedLogger::init(vec![TermLogger::new(
            LevelFilter::from_str(configuration.minimum_log_level.as_str()).unwrap(),
            Config::default(),
            TerminalMode::Mixed,
            ColorChoice::Auto,
        )])
        .unwrap();

        info!("Starting Cacheus server...");

        let mut caches = HashMap::new();

        // Initialize caches from configuration
        for cache in &configuration.caches {
            cache.add_cache(&mut caches);
        }
        
        let mut server = CacheusServer {
            configuration: configuration.clone(),
            caches: Arc::new(caches),
            metrics: Metrics::new(),
        };

        // Initialize middlewares
        for middleware in &mut server.configuration.middlewares {
            info!("Initializing middleware '{:?}'...", middleware);
            middleware.init().await;
        }

        let server = Arc::new(server);
        let fast_plan = fast_http1::FastHttp1Plan::build(&server).map(Arc::new);

        let service_address = SocketAddr::from(([0, 0, 0, 0], server.configuration.listening_port));
        info!("Service listening on http://{}",service_address);
        let service = async {
            let listener = TcpListener::bind(service_address).await.unwrap();
            // We start a loop to continuously accept incoming connections
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = stream.set_nodelay(true);
                let server = server.clone();
                if configuration.http2_only {
                    let io = TokioIo::new(stream);
                    tokio::task::spawn(async move {
                        trace!("Listening for http2 connections...");
                        let server_for_metrics = server.clone();
                        if let Err(err) = http2::Builder::new(TokioExecutor)
                            .adaptive_window(true)
                            .max_concurrent_streams(1024)
                            .serve_connection(io, service_fn(move |req| CacheusServer::call_async(server.clone(), req)))
                            .await
                        {
                            server_for_metrics.metrics.connection_reset.inc();
                            warn!("Error serving connection: {:?}", err);
                        }
                    });
                } else if let Some(plan) = fast_plan.clone() {
                    tokio::task::spawn(async move {
                        fast_http1::serve_connection(server, plan, stream).await;
                    });
                } else {
                    let io = TokioIo::new(stream);
                    tokio::task::spawn(async move {
                        trace!("Listening for http1 connections...");
                        let server_for_metrics = server.clone();
                        if let Err(err) = http1::Builder::new()
                            .serve_connection(io, service_fn(move |req| CacheusServer::call_async(server.clone(), req)))
                            .await
                        {
                            server_for_metrics.metrics.connection_reset.inc();
                            warn!("Error serving connection: {:?}", err);
                        }
                    });
                }
            }
        };

        let prom_address: SocketAddr = ([0, 0, 0, 0], server.configuration.prometheus_port).into();
        info!("Prometheus listening on http://{}", prom_address);
        let prometheus = async {
            let listener = TcpListener::bind(prom_address).await.unwrap();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let io = TokioIo::new(stream);
                let server = server.clone();
                tokio::task::spawn(async move {
                    if let Err(err) = http1::Builder::new()
                        .serve_connection(io, service_fn(move |req| CacheusServer::prometheus(server.clone(), req)))
                        .await
                    {
                        warn!("Error serving prom connection: {:?}", err);
                    }
                });
            }
        };

        let health_address: SocketAddr = ([0, 0, 0, 0], server.configuration.healthcheck_port).into();
        info!("Healthcheck listening on http://{}", health_address);
        let healthcheck = async {
            let listener = TcpListener::bind(health_address).await.unwrap();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let io = TokioIo::new(stream);
                tokio::task::spawn(async move {
                    //let server = server.clone();
                    if let Err(err) = http1::Builder::new()
                        .serve_connection(io, service_fn(|req| CacheusServer::healthcheck(req)))
                        .await
                    {
                        warn!("Error serving healthcheck connection: {:?}", err);
                    }
                });
            }
        };

        info!("Ready to rock!");

        join!(service, prometheus, healthcheck);

        Ok(())
    }

    async fn healthcheck(_req: Request<hyper::body::Incoming>) -> Result<Response<BufferedBody>, hyper::Error>
    {
        Ok(Response::new(BufferedBody::from_body(b"Healthy")))
    }

    async fn prometheus(
        server: Arc<CacheusServer>, _: Request<hyper::body::Incoming>,
    ) -> Result<Response<BufferedBody>, hyper::Error>
    {
        Ok(Response::new(BufferedBody::from_body(&server.metrics.encode())))
    }

    pub(crate) async fn call_async(
        service: Arc<CacheusServer>, request: Request<Incoming>,
    ) -> Result<Response<BufferedBody>, CacheusError>
    {
        trace!("Request received");

        // Request buffering (skip allocation/polling for body-less requests)
        let (parts, body) = request.into_parts();
        let buffered_body = if body.is_end_stream() {
            BufferedBody::default()
        } else {
            BufferedBody::collect_buffered(body).await.unwrap()
        };
        let buffered_request = Request::from_parts(parts, buffered_body);

        CacheusServer::call_buffered(&service, buffered_request).await
    }

    pub(crate) async fn call_buffered(
        service: &Arc<CacheusServer>, request: Request<BufferedBody>,
    ) -> Result<Response<BufferedBody>, CacheusError>
    {
        let mut context = CallContext {
            caches: service.caches.clone(),
            ..Default::default()
        };

        let response = CacheusServer::handle(service, &mut context, request).await;

        let elapsed = context.received_at.elapsed().as_secs_f64();
        let cache_status = context.cache_status();
        match response {
            Ok(ok) => {
                service.metrics.observe_request(cache_status, Some(ok.status().as_u16()), elapsed);
                Ok(ok)
            }
            Err(e) => {
                service.metrics.observe_request(cache_status, None, elapsed);
                Err(e)
            }
        }
    }

    async fn handle(service: &Arc<CacheusServer>, context: &mut CallContext, mut request: Request<BufferedBody>) -> Result<Response<BufferedBody>, CacheusError>
    {
        let response = CacheusServer::run_middlewares(&service.configuration, context, &mut request).await;

        response.ok_or_else(|| CacheusError { message: "No response generated by middlewares".to_string() })
    }

    async fn run_middlewares(configuration: &Configuration, context: &mut CallContext, request: &mut Request<BufferedBody>) -> Option<Response<BufferedBody>>
    {
        let mut response: Option<Response<BufferedBody>> = None;
        let mut i = 0;

        // Evaluate middlewares until one returns a response
        for middleware in &configuration.middlewares {
            i += 1;
            if let Some(r) = middleware.on_request(context, request).await {
                response = Some(r);
                break; // On the first middleware that returns a response, we stop processing
            }
        }

        // In reverse order, apply middlewares on the response, starting from the one that produced the response
        for j in (0..i).rev() {
            configuration.middlewares[j].on_response(context, request, &mut response).await;
        }

        response
    }

}

pub struct CallContext {
    pub(crate) cache_status: Option<&'static str>,
    pub(crate) cache_outcome: Option<&'static str>,
    pub(crate) forward_target: Option<String>,
    extra_vars: Option<HashMap<String, String>>,
    stale_response: Option<Response<BufferedBody>>,
    caches: Arc<HashMap<String, (CacheConfig, CacheStore)>>,
    received_at: std::time::Instant,
    /// Held while this request fetches an entry that concurrent misses wait for.
    fetch: Option<store::FetchGuard>,
}

impl Default for CallContext {
    fn default() -> Self {
        Self {
            cache_status: None,
            cache_outcome: None,
            forward_target: None,
            extra_vars: None,
            stale_response: None,
            caches: Arc::default(),
            received_at: std::time::Instant::now(),
            fetch: None,
        }
    }
}

impl CallContext {
    /// `na` when no cache middleware ran.
    #[inline]
    pub(crate) fn cache_status(&self) -> &str {
        self.cache_status.unwrap_or(cache_status::UNKNOWN)
    }

    #[cfg(test)]
    pub(crate) fn set_extra_var(&mut self, name: &str, value: String) {
        self.extra_vars
            .get_or_insert_with(HashMap::new)
            .insert(name.to_string(), value);
    }

    #[inline]
    pub(crate) fn extra_var(&self, name: &str) -> Option<&str> {
        self.extra_vars.as_ref()?.get(name).map(String::as_str)
    }
}

pub(crate) struct CacheusError
{
    message: String,
}

impl std::fmt::Debug for CacheusError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "CacheusError: {}", self.message)
    }
}

impl Display for CacheusError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "CacheusError: {}", self.message)
    }
}

impl StdError for CacheusError {}
unsafe impl Send for CacheusError {}
unsafe impl Sync for CacheusError {}

#[cfg(test)]
mod tests
{
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::config::cache::CachedResponse;

    const UPSTREAM_OK: u8 = 0;
    const UPSTREAM_UNAVAILABLE: u8 = 1;
    /// Answers OK after a delay, so that concurrent requests overlap.
    const UPSTREAM_SLOW: u8 = 2;
    const STALE_BODY: &[u8] = b"stale";
    const UNAVAILABLE_BODY: &[u8] = b"unavailable";
    const FRESH_BODY: &[u8] = b"fresh";
    const CACHE_NAME: &str = "files";

    struct Upstream
    {
        address: String,
        mode: Arc<AtomicU8>,
        calls: Arc<AtomicUsize>,
    }

    async fn start_upstream(mode: u8) -> Upstream
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let mode = Arc::new(AtomicU8::new(mode));
        let calls = Arc::new(AtomicUsize::new(0));
        let (server_mode, server_calls) = (mode.clone(), calls.clone());
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (mode, calls) = (server_mode.clone(), server_calls.clone());
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let _ = stream.read(&mut buffer).await;
                    calls.fetch_add(1, Ordering::SeqCst);
                    if mode.load(Ordering::SeqCst) == UPSTREAM_SLOW {
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    }
                    let response: Vec<u8> = match mode.load(Ordering::SeqCst) {
                        UPSTREAM_UNAVAILABLE => [b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 11\r\nConnection: close\r\n\r\n".as_slice(), UNAVAILABLE_BODY].concat(),
                        _ => [b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n".as_slice(), FRESH_BODY].concat(),
                    };
                    let _ = stream.write_all(&response).await;
                });
            }
        });
        Upstream { address, mode, calls }
    }

    async fn start_server(upstream: &Upstream, retry_delay_seconds: u64) -> Arc<CacheusServer>
    {
        start_server_when(upstream, retry_delay_seconds, "status_code_is: 200", true).await
    }

    async fn start_server_when(upstream: &Upstream, retry_delay_seconds: u64, when: &str, coalesce_misses: bool) -> Arc<CacheusServer>
    {
        let yaml = format!(
            "middlewares:
  - use_cache:
      cache_name: {CACHE_NAME}
      retry_delay_seconds: {retry_delay_seconds}
      coalesce_misses: {coalesce_misses}
      when:
        {when}
  - forward_request:
      target_host: {}
caches:
  - in_memory:
      name: {CACHE_NAME}
      ttl_seconds: 60
",
            upstream.address
        );
        let mut configuration: Configuration = serde_yaml::from_str(&yaml).unwrap();
        for middleware in &mut configuration.middlewares {
            middleware.init().await;
        }
        let mut caches = HashMap::new();
        for cache in &configuration.caches {
            cache.add_cache(&mut caches);
        }
        Arc::new(CacheusServer { configuration, caches: Arc::new(caches), metrics: Metrics::new() })
    }

    async fn start_server_with_stale_entry(upstream: &Upstream, retry_delay_seconds: u64) -> Arc<CacheusServer>
    {
        start_server_with_stale_entry_at(upstream, retry_delay_seconds, "/file").await
    }

    async fn start_server_with_stale_entry_at(upstream: &Upstream, retry_delay_seconds: u64, uri: &str) -> Arc<CacheusServer>
    {
        let server = start_server(upstream, retry_delay_seconds).await;
        let (cache_config, store) = server.caches.get(CACHE_NAME).unwrap();
        let key = cache_config.create_key(&Request::builder().uri(uri).body(BufferedBody::default()).unwrap());
        let response = Response::builder().status(200).body(BufferedBody::from_body(STALE_BODY)).unwrap();
        store.insert(key, CachedResponse::new(0, response));
        server
    }

    fn request() -> Request<BufferedBody>
    {
        Request::builder().uri("/file").body(BufferedBody::default()).unwrap()
    }

    async fn call(server: &Arc<CacheusServer>) -> (String, Vec<u8>)
    {
        let (status, _, body) = call_with_code(server).await;
        (status, body)
    }

    async fn call_with_code(server: &Arc<CacheusServer>) -> (String, u16, Vec<u8>)
    {
        let mut context = CallContext { caches: server.caches.clone(), ..Default::default() };
        let response = CacheusServer::handle(server, &mut context, request()).await.unwrap();
        let status = context.cache_status.unwrap_or_default().to_string();
        (status, response.status().as_u16(), response.body().body_bytes().to_vec())
    }

    const SENTENCE: &str = "$method $path_decoded: $cache_outcome, $status, $body_size";
    const ARTIFACT: &str = "/storage/o/models%2Fb%2Fapac%2Fp.bin?alt=media";

    async fn render(server: &Arc<CacheusServer>, uri: &str, template: &str) -> String
    {
        let mut context = CallContext { caches: server.caches.clone(), ..Default::default() };
        let request = Request::builder().method("GET").uri(uri).body(BufferedBody::default()).unwrap();
        let request_copy = Request::builder().method("GET").uri(uri).body(BufferedBody::default()).unwrap();
        let response = CacheusServer::handle(server, &mut context, request).await.ok();
        variables::render(template, &context, Some(&request_copy), &response)
    }

    #[tokio::test]
    async fn log_line_reads_as_a_sentence_on_a_miss_then_a_hit()
    {
        let upstream = start_upstream(UPSTREAM_OK).await;
        let server = start_server(&upstream, 60).await;

        assert_eq!(render(&server, ARTIFACT, SENTENCE).await, "GET /storage/o/models/b/apac/p.bin?alt=media: fetched from the target and cached, 200, 5 B");
        assert_eq!(render(&server, ARTIFACT, SENTENCE).await, "GET /storage/o/models/b/apac/p.bin?alt=media: served from cache, 200, 5 B");
    }

    #[tokio::test]
    async fn status_and_target_on_a_miss_then_a_hit()
    {
        let upstream = start_upstream(UPSTREAM_OK).await;
        let server = start_server(&upstream, 60).await;
        let template = "$cache_status $forward_target $body_bytes";
        let target = format!("http://{}{ARTIFACT}", upstream.address);

        assert_eq!(render(&server, ARTIFACT, template).await, format!("miss {target} 5"));
        assert_eq!(render(&server, ARTIFACT, template).await, "hit - 5");
        assert!(render(&server, ARTIFACT, "$duration_ms").await.parse::<u64>().is_ok());
    }

    #[tokio::test]
    async fn skipped_cache_reports_a_bypass_and_stores_nothing()
    {
        let upstream = start_upstream(UPSTREAM_OK).await;
        let server = start_server_when(&upstream, 60, "not: { path_contains: '*latest.json*' }", true).await;
        let template = "$cache_status, $cache_outcome, $status";

        assert_eq!(render(&server, "/storage/o/latest.json", template).await, "bypass, forwarded without caching, 200");
        assert_eq!(render(&server, "/storage/o/latest.json", template).await, "bypass, forwarded without caching, 200");
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
        assert_eq!(render(&server, ARTIFACT, template).await, "miss, fetched from the target and cached, 200");
    }

    #[tokio::test]
    async fn miss_not_stored_says_so()
    {
        let upstream = start_upstream(UPSTREAM_UNAVAILABLE).await;
        let server = start_server(&upstream, 0).await;

        assert_eq!(render(&server, ARTIFACT, "$cache_status, $cache_outcome, $status").await, "miss, fetched from the target, not cached, 503");
    }

    async fn concurrent_statuses(server: &Arc<CacheusServer>, count: usize) -> Vec<String>
    {
        let calls = (0..count).map(|_| render(server, ARTIFACT, "$cache_status $status $body_bytes"));
        let mut statuses = futures::future::join_all(calls).await;
        statuses.sort();
        statuses
    }

    #[tokio::test]
    async fn concurrent_misses_fetch_once()
    {
        let upstream = start_upstream(UPSTREAM_SLOW).await;
        let server = start_server(&upstream, 60).await;

        let statuses = concurrent_statuses(&server, 5).await;

        assert_eq!(statuses, [vec!["coalesced 200 5".to_string(); 4], vec!["miss 200 5".to_string()]].concat());
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
        assert_eq!(render(&server, ARTIFACT, "$cache_status").await, "hit");
    }

    #[tokio::test]
    async fn concurrent_misses_each_fetch_without_the_flag()
    {
        let upstream = start_upstream(UPSTREAM_SLOW).await;
        let server = start_server_when(&upstream, 60, "status_code_is: 200", false).await;

        let statuses = concurrent_statuses(&server, 5).await;

        assert_eq!(statuses, vec!["miss 200 5".to_string(); 5]);
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn concurrent_refreshes_of_a_stale_entry_fetch_once()
    {
        let upstream = start_upstream(UPSTREAM_SLOW).await;
        let server = start_server_with_stale_entry_at(&upstream, 60, ARTIFACT).await;

        let statuses = concurrent_statuses(&server, 5).await;

        assert_eq!(statuses, [vec!["coalesced 200 5".to_string(); 4], vec!["miss 200 5".to_string()]].concat());
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stale_entry_is_served_without_calling_the_upstream_during_the_retry_delay()
    {
        let upstream = start_upstream(UPSTREAM_UNAVAILABLE).await;
        let server = start_server_with_stale_entry(&upstream, 60).await;

        assert_eq!(call(&server).await, (cache_status::STALE.to_string(), STALE_BODY.to_vec()));
        assert_eq!(call(&server).await, (cache_status::STALE.to_string(), STALE_BODY.to_vec()));

        assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn fresh_entry_replaces_the_stale_entry_once_the_upstream_answers()
    {
        let upstream = start_upstream(UPSTREAM_UNAVAILABLE).await;
        let server = start_server_with_stale_entry(&upstream, 0).await;
        assert_eq!(call(&server).await, (cache_status::STALE.to_string(), STALE_BODY.to_vec()));
        upstream.mode.store(UPSTREAM_OK, Ordering::SeqCst);

        assert_eq!(call(&server).await, (cache_status::MISS.to_string(), FRESH_BODY.to_vec()));
        assert_eq!(call(&server).await, (cache_status::HIT.to_string(), FRESH_BODY.to_vec()));
    }

    #[tokio::test]
    async fn cold_miss_failure_replays_the_failed_response_during_the_retry_delay()
    {
        let upstream = start_upstream(UPSTREAM_UNAVAILABLE).await;
        let server = start_server(&upstream, 60).await;

        let (status, code, body) = call_with_code(&server).await;
        assert_eq!((status.as_str(), code, body.as_slice()), (cache_status::MISS, 503, UNAVAILABLE_BODY));
        let (status, code, body) = call_with_code(&server).await;
        assert_eq!((status.as_str(), code, body.as_slice()), (cache_status::DELAYED, 503, UNAVAILABLE_BODY));

        assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cold_miss_is_retried_once_the_delay_is_over()
    {
        let upstream = start_upstream(UPSTREAM_UNAVAILABLE).await;
        let server = start_server(&upstream, 1).await;
        call(&server).await;
        assert_eq!(call(&server).await.0, cache_status::DELAYED);
        upstream.mode.store(UPSTREAM_OK, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        assert_eq!(call(&server).await, (cache_status::MISS.to_string(), FRESH_BODY.to_vec()));
        assert_eq!(call(&server).await, (cache_status::HIT.to_string(), FRESH_BODY.to_vec()));
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cold_miss_is_retried_each_time_without_retry_delay()
    {
        let upstream = start_upstream(UPSTREAM_UNAVAILABLE).await;
        let server = start_server(&upstream, 0).await;

        call(&server).await;
        call(&server).await;

        assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn upstream_is_called_each_time_without_retry_delay()
    {
        let upstream = start_upstream(UPSTREAM_UNAVAILABLE).await;
        let server = start_server_with_stale_entry(&upstream, 0).await;

        call(&server).await;
        call(&server).await;

        assert_eq!(upstream.calls.load(Ordering::SeqCst), 2);
    }
}