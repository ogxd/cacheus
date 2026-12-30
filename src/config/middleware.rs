use std::{str::FromStr, sync::Arc, time::Duration};

use hyper::{header::{HeaderName, HeaderValue}, Request, Response, Uri};
use serde::{Deserialize, Serialize};
use serde_inline_default::serde_inline_default;
use crate::{CallContext, buffered_body::BufferedBody, cache_status, config::{cache::{CacheConfig, CachedResponse}, conditions::Condition}, store::{self, CacheStore, Join}, variables};
use reqwest as rw;

trait Middleware {
    async fn init(&mut self) {}
    async fn on_request(&self, _context: &mut CallContext, _request: &mut Request<BufferedBody>) -> Option<Response<BufferedBody>> { None }
    async fn on_response(&self, _context: &mut CallContext, _request: &Request<BufferedBody>, _response: &mut Option<Response<BufferedBody>>) {}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MiddlewareEnum {
    Block { block_request: Block },
    Cache { use_cache: CacheMiddleware }, // TODO: Support HTTP cache headers, validation, etc.
    Forward { forward_request: Forward }, // TODO: Support multiple targets, DNS load balancing, redirects, etc.
    AddHeader { add_response_header: AddHeader }, // TODO: If before forward: add request header, else add response header? Or separate types?
    ReplaceResponseBody { replace_response_body: ReplaceResponseBody },
    Log { log: Log },
    // TODO: RateLimit, Compress, 
}

impl MiddlewareEnum {

    pub async fn init(&mut self) {
        match self {
            MiddlewareEnum::Block { block_request } => block_request.init().await,
            MiddlewareEnum::Cache { use_cache } => use_cache.init().await,
            MiddlewareEnum::Forward { forward_request } => forward_request.init().await,
            MiddlewareEnum::AddHeader { add_response_header } => add_response_header.init().await,
            MiddlewareEnum::ReplaceResponseBody { replace_response_body } => replace_response_body.init().await,
            MiddlewareEnum::Log { log } => log.init().await,
        }
    }

    pub async fn on_request(&self, context: &mut CallContext, request: &mut Request<BufferedBody>) -> Option<Response<BufferedBody>> {
        debug!("Processing middleware request: {:?}", self);
        match self {
            MiddlewareEnum::Block { block_request } => block_request.on_request(context, request).await,
            MiddlewareEnum::Cache { use_cache } => use_cache.on_request(context, request).await,
            MiddlewareEnum::Forward { forward_request } => forward_request.on_request(context, request).await,
            MiddlewareEnum::AddHeader { add_response_header } => add_response_header.on_request(context, request).await,
            MiddlewareEnum::ReplaceResponseBody { replace_response_body } => replace_response_body.on_request(context, request).await,
            MiddlewareEnum::Log { log } => log.on_request(context, request).await,
        }
    }

    pub async fn on_response(&self, context: &mut CallContext, request: &Request<BufferedBody>, response: &mut Option<Response<BufferedBody>>) {
        debug!("Processing middleware response: {:?}", self);
        match self {
            MiddlewareEnum::Block { block_request } => block_request.on_response(context, request, response).await,
            MiddlewareEnum::Cache { use_cache } => use_cache.on_response(context, request, response).await,
            MiddlewareEnum::Forward { forward_request } => forward_request.on_response(context, request, response).await,
            MiddlewareEnum::AddHeader { add_response_header } => add_response_header.on_response(context, request, response).await,
            MiddlewareEnum::ReplaceResponseBody { replace_response_body } => replace_response_body.on_response(context, request, response).await,
            MiddlewareEnum::Log { log } => log.on_response(context, request, response).await,
        }
    }
}

#[serde_inline_default]
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Block {
    #[serde_inline_default(403)]
    pub status_code: u16,
    #[serde(default)]
    pub when: Option<Condition>,
}

impl Middleware for Block {
    async fn on_request(&self, _context: &mut CallContext, request: &mut Request<BufferedBody>) -> Option<Response<BufferedBody>> {
        if !self.when.as_ref().is_none_or(|w| w.evaluate(&request)) {
            return None;
        }
        return Some(Response::builder().status(self.status_code).body(BufferedBody::from_body(b"Blocked by cacheus")).unwrap());
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CacheMiddleware {
    pub cache_name: String,
    #[serde(default)]
    pub when: Option<Condition>,
    /// After an upstream failure, the target is not called for this delay: the stale entry is served, or the failed response when there is none.
    #[serde(default = "default_retry_delay_seconds")]
    pub retry_delay_seconds: u64,
    /// Concurrent misses on the same key wait for the first one's response instead of each calling the target.
    #[serde(default)]
    pub coalesce_misses: bool,
}

fn default_retry_delay_seconds() -> u64 {
    60
}

impl CacheMiddleware {
    fn retry_delay(&self) -> Duration {
        Duration::from_secs(self.retry_delay_seconds)
    }

    fn set_status(context: &mut CallContext, status: &str) {
        context.variables.insert(cache_status::VARIABLE.to_string(), status.to_string());
    }

    fn set_outcome(context: &mut CallContext, outcome: &str) {
        context.variables.insert(cache_status::OUTCOME_VARIABLE.to_string(), outcome.to_string());
    }

    fn has_status(context: &CallContext, status: &str) -> bool {
        context.variables.get(cache_status::VARIABLE).is_some_and(|v| v == status)
    }

    fn served_from_cache(context: &CallContext) -> bool {
        [cache_status::HIT, cache_status::STALE, cache_status::DELAYED, cache_status::COALESCED].iter().any(|status| Self::has_status(context, status))
    }

    async fn fresh_entry(cache_config: &CacheConfig, cache_instance: &CacheStore, key: u128) -> Option<Response<BufferedBody>> {
        let cached_response = cache_instance.get(key).await?;
        let current_epoch: u64 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        (current_epoch.saturating_sub(cached_response.insertion_epoch) <= cache_config.ttl_seconds()).then(|| cached_response.response.clone())
    }

    /// Fetches only if no other request is fetching this key, otherwise waits for its response.
    /// Some(response) when the request is answered, None when it must be forwarded: then this request leads the fetch, or the fetch it waited for ended without a response.
    async fn join_fetch(&self, context: &mut CallContext, cache_config: &CacheConfig, cache_instance: &CacheStore, key: u128) -> Option<Response<BufferedBody>> {
        if !self.coalesce_misses {
            return None;
        }
        match cache_instance.inflight().join(key) {
            Join::Leader(guard) => {
                // The previous fetch may have stored the entry between the lookup and the join
                if let Some(response) = Self::fresh_entry(cache_config, cache_instance, key).await {
                    Self::set_status(context, cache_status::HIT);
                    return Some(response);
                }
                context.fetch = Some(guard);
                None
            }
            Join::Follower(receiver) => {
                let response = store::wait(receiver).await?;
                Self::set_status(context, cache_status::COALESCED);
                Some(response)
            }
        }
    }

    /// Answer during the retry delay when the target failed without any response (transport error).
    fn unreachable_response(&self) -> Response<BufferedBody> {
        Response::builder()
            .status(502)
            .header("Retry-After", self.retry_delay_seconds)
            .body(BufferedBody::from_body(b"Target unreachable, retry later"))
            .unwrap()
    }
}

// - Stale
// [Cache::on_request] lookup: expired -> [Forward::on_request] failed -> [Forward::on_response] -> [Cache::on_response] no response: lookup: expired: mark stale
// - Miss
// [Cache::on_request] lookup: not found -> [Forward::on_request] -> [Forward::on_response] -> [Cache::on_response] response: insert
// [Cache::on_request] lookup: error -> [Forward::on_request] -> [Forward::on_response] -> [Cache::on_response] response: insert
// - Hit
// [Cache::on_request] lookup: found -> [Cache::on_response] response + hit context: no insert
impl Middleware for CacheMiddleware {
    async fn on_request(&self, context: &mut CallContext, request: &mut Request<BufferedBody>) -> Option<Response<BufferedBody>> {
        if !self.when.as_ref().is_none_or(|w| w.evaluate(&request)) {
            Self::set_status(context, cache_status::BYPASS);
            return None;
        }
        let caches = context.caches.clone();
        let Some((cache_config, cache_instance)) = caches.get(&self.cache_name) else {
            log::error!("No cache named '{}' found. Verify configuration.", self.cache_name);
            // Cache not found, treat as miss
            Self::set_status(context, cache_status::MISS);
            return None;
        };
        let key = cache_config.create_key(&request);
        let Some(cached_response) = cache_instance.get(key).await else {
            if cache_instance.retry().is_delayed(key) {
                let response = cache_instance.retry().failed_response(key).unwrap_or_else(|| self.unreachable_response());
                Self::set_status(context, cache_status::DELAYED);
                return Some(response);
            }
            if let Some(response) = self.join_fetch(context, cache_config, cache_instance, key).await {
                return Some(response);
            }
            Self::set_status(context, cache_status::MISS);
            return None;
        };

        let current_epoch: u64 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        if current_epoch.saturating_sub(cached_response.insertion_epoch) <= cache_config.ttl_seconds() {
            Self::set_status(context, cache_status::HIT);
            return Some(cached_response.response.clone());
        }

        if cache_instance.retry().is_delayed(key) {
            Self::set_status(context, cache_status::STALE);
            return Some(cached_response.response.clone());
        }

        if let Some(response) = self.join_fetch(context, cache_config, cache_instance, key).await {
            return Some(response);
        }
        if self.coalesce_misses && context.fetch.is_none() {
            // The fetch this request waited for failed: serve the stale entry, as it did
            Self::set_status(context, cache_status::STALE);
            return Some(cached_response.response.clone());
        }

        // Stale entry! We keep it in case we need it later
        context.stale_response.replace(cached_response.response.clone());
        // Stale is considered a miss in the context of the a fresh lookup
        Self::set_status(context, cache_status::MISS);
        return None;
    }

    async fn on_response(&self, context: &mut CallContext, request: &Request<BufferedBody>, response: &mut Option<Response<BufferedBody>>) {
        // Here we have a problem: imagine we only want to cache 200 OK responses, so we add when: status_code_is: 200. 
        // If the response is 404, we may want to return a stale instead of a miss. But since the when condition fails, we won't even look into the cache.
        // To handle such case, we handle the stale logic before the when condition.
        if Self::served_from_cache(context) || Self::has_status(context, cache_status::BYPASS) {
            return;
        }
        let Some((cache_config, cache_instance)) = context.caches.get(&self.cache_name) else {
            return;
        };
        let key = cache_config.create_key(&request);
        let has_response = response.is_some();
        let when_applies = self.when.as_ref().is_none_or(|w| w.evaluate_with_response(&request, &response));
        if !has_response || !when_applies {
            cache_instance.retry().record_failure(key, self.retry_delay(), response.clone());
            if context.stale_response.is_some() {
                Self::set_status(context, cache_status::STALE);
                response.replace(context.stale_response.take().unwrap());
            } else {
                Self::set_outcome(context, if has_response { cache_status::OUTCOME_NOT_STORED } else { cache_status::OUTCOME_TARGET_FAILED });
            }
            if let Some(fetch) = context.fetch.take() {
                fetch.publish(response.clone());
            }
            return;
        }
        let insertion_epoch: u64 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        cache_instance.insert(key, CachedResponse { insertion_epoch: insertion_epoch, response: response.clone().unwrap() });
        if let Some(fetch) = context.fetch.take() {
            fetch.publish(response.clone());
        }
        cache_instance.retry().clear(key);
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Forward {
    pub target_host: String,
    pub enforce_http2: bool,
    pub enforce_http: bool,
    /// Nagle algorithm can cause delays in sending small packets.
    /// Default is disabled.
    pub use_nagle: bool,
    /// The maximum number of redirects to follow. Set 0 to disable redirects.
    /// Default is 3.
    pub max_redirects: u8,
    /// Maximum time to establish the connection to the target.
    /// Default is 5 seconds.
    pub connect_timeout_seconds: u64,
    /// Maximum time for the whole upstream call, body included.
    /// Default is 60 seconds.
    pub timeout_seconds: u64,
    pub scheme: Option<String>,
    pub when: Option<Condition>,
    #[serde(skip)]
    pub client: Option<Arc<rw::Client>>,
}

impl Default for Forward {
    fn default() -> Self {
        Self {
            target_host: "".to_string(),
            enforce_http2: false,
            enforce_http: false,
            use_nagle: false,
            max_redirects: 3,
            connect_timeout_seconds: 5,
            timeout_seconds: 60,
            scheme: None,
            when: None,
            client: None,
        }
    }
}

impl Middleware for Forward {

    async fn init(&mut self) {
        let mut builder = rw::Client::builder();

        if self.max_redirects > 0 {
            builder = builder.redirect(rw::redirect::Policy::limited(3));
        } else {
            builder = builder.redirect(rw::redirect::Policy::none());
        }

        builder = builder.tcp_nodelay(!self.use_nagle);
        builder = builder.connect_timeout(Duration::from_secs(self.connect_timeout_seconds));
        builder = builder.timeout(Duration::from_secs(self.timeout_seconds));

        // Try to honor HTTP/2 vs HTTP/1 preferences when specified.
        if self.enforce_http2 {
            builder = builder.http2_prior_knowledge();
        }
        if self.enforce_http {
            builder = builder.http1_only();
        }

        let client = builder
            .build()
            .expect("Failed to build reqwest client");

        self.client = Some(Arc::new(client));
    }

    async fn on_request(&self, context: &mut CallContext, request: &mut Request<BufferedBody>) -> Option<Response<BufferedBody>> {
        if !self.when.as_ref().is_none_or(|w| w.evaluate(&request)) {
            return None;
        }
        let target_host = match request.headers().get("x-target-host") {
            Some(value) => value.to_str().unwrap().to_string(),
            None => self.target_host.clone(),
        };

        if target_host.is_empty() {
            panic!("Missing X-Target-Host header! Can't forward the request.");
        }

        let target_uri = Uri::builder()
            .scheme(self.scheme.clone().unwrap_or("http".to_string()).as_str()) // Suboptimal
            .authority(target_host.clone())
            .path_and_query(request.uri().path_and_query().unwrap().clone())
            .build()
            .expect("Failed to build target URI");

        context.variables.insert(variables::FORWARD_TARGET.to_string(), target_uri.to_string());

        // Build reqwest request
        let url = target_uri.to_string();
        let client = self.client.as_ref().expect("Client not initialized");
        let mut req_builder = client.request(
            reqwest::Method::from_bytes(request.method().as_str().as_bytes()).unwrap(),
            &url,
        );

        // Copy headers, skipping hop-by-hop or ones managed by reqwest
        // - Skip "host"; reqwest sets it from URL
        // - Skip "accept-encoding" to avoid auto-compression issues
        // - Content-Length will be set by reqwest based on body
        for (name, value) in request.headers().iter() {
            let name_str = name.as_str();
            if name_str.eq_ignore_ascii_case("host") || name_str.eq_ignore_ascii_case("accept-encoding") || name_str.eq_ignore_ascii_case("content-length") {
                continue;
            }
            req_builder = req_builder.header(name, value);
        }

        // Attach body
        let body_bytes = request.body().body_bytes();
        if !body_bytes.is_empty() {
            req_builder = req_builder.body(body_bytes.to_vec());
        }

        // Returning no response lets the cache middleware serve a stale entry
        let res = match req_builder.send().await {
            Ok(res) => res,
            Err(e) => {
                warn!("Failed to send request to {}: {}", target_host, e);
                return None;
            }
        };

        // Map back to hyper::Response<BufferedBody>
        let status = res.status();
        let mut builder = Response::builder().status(status);

        // Headers
        {
            let headers_mut = builder.headers_mut().unwrap();
            for (k, v) in res.headers().iter() {
                // reqwest's HeaderName/Value are re-exported from http, compatible with hyper
                headers_mut.insert(k.clone(), v.clone());
            }
        }

        let bytes = match res.bytes().await {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!("Failed to read response body from {}: {}", target_host, e);
                return None;
            }
        };
        // A large artifact would otherwise be held twice until the request ends
        let body = BufferedBody::from_bytes(bytes);
        let response = builder.body(body).expect("Failed to build response");
        return Some(response);
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AddHeader {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub when: Option<Condition>,
}

impl Middleware for AddHeader {

    async fn on_response(&self, _context: &mut CallContext, request: &Request<BufferedBody>, response: &mut Option<Response<BufferedBody>>) {
        if !self.when.as_ref().is_none_or(|w| w.evaluate_with_response(&request, &response)) {
            return;
        }
        let value = variables::render(&self.value, _context, response);
        if let Some(response) = response {
            // Insert the header
            response.headers_mut().insert(
                HeaderName::from_str(self.name.as_str()).unwrap(), // Clearly not optimal
                HeaderValue::from_str(value.as_str()).unwrap());
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReplaceResponseBody {
    pub find: String,
    pub replacement: String,
    #[serde(default)]
    pub when: Option<Condition>,
}

impl Middleware for ReplaceResponseBody {

    async fn on_response(&self, _context: &mut CallContext, request: &Request<BufferedBody>, response: &mut Option<Response<BufferedBody>>) {
        if !self.when.as_ref().is_none_or(|w| w.evaluate_with_response(&request, &response)) {
            return;
        }
        if let Some(response) = response {
            if let Some(content_type) = response.headers().get("content-type") {
                if content_type.to_str().unwrap().contains("json") {
                    let content_length = response.body_mut().replace_strings(&self.find, &self.replacement);
                    // Response length may have changed, so we need to update the content-length header
                    response.headers_mut().insert("content-length", content_length.to_string().parse().unwrap());
                }
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Log {
    pub level: String,
    pub value: String,
    #[serde(default)]
    pub when: Option<Condition>,
}

impl Middleware for Log {

    async fn on_response(&self, _context: &mut CallContext, request: &Request<BufferedBody>, response: &mut Option<Response<BufferedBody>>) {
        if !self.when.as_ref().is_none_or(|w| w.evaluate_with_response(&request, &response)) {
            return;
        }
        let value = variables::render(&self.value, _context, response);
        log::log!(log::Level::from_str(self.level.as_str()).unwrap_or(log::Level::Info), "{}", value);
    }
}

#[cfg(test)]
mod tests {
    use log::LevelFilter;
    use simplelog::{ColorChoice, CombinedLogger, Config, TermLogger, TerminalMode};

    use super::*;
    use crate::config::CacheConfig;

    #[test]
    fn retry_delay_defaults_to_sixty_seconds()
    {
        let middleware: CacheMiddleware = serde_yaml::from_str("cache_name: files").unwrap();

        assert_eq!(middleware.retry_delay_seconds, 60);
    }

    #[tokio::test]
    async fn test_cache_middleware() {

        // Configure logging to print to console
        CombinedLogger::init(vec![TermLogger::new(
            LevelFilter::Debug,
            Config::default(),
            TerminalMode::Mixed,
            ColorChoice::Auto,
        )])
        .unwrap();

        // Create middleware
        let middleware = CacheMiddleware {
            cache_name: "test_cache".to_string(),
            when: None,
            retry_delay_seconds: 0,
            coalesce_misses: false,
        };

        // Create cache
        let mut caches = std::collections::HashMap::new();
        let cache_config = CacheConfig::InMemory { in_memory: crate::config::cache::MemoryCache {
                name: "test_cache".to_string(),
                memory_size_bytes: 1024,
                ttl_seconds: 2,
                ..Default::default()
            }
        };
        cache_config.add_cache(&mut caches);
        assert!(caches.contains_key("test_cache"));

        // Create call context
        let mut call_context = CallContext {
            caches: Arc::new(caches),
            ..Default::default()
        };

        // Create request
        let mut request = Request::builder().uri("/test").body(BufferedBody::default()).unwrap();
        let mut remote_response = Some(Response::builder().status(200).body(BufferedBody::from_body(b"Hello, world!")).unwrap());

        // Call middleware first, expecting a miss
        let cache_response = middleware.on_request(&mut call_context, &mut request).await;
        middleware.on_response(&mut call_context, &request, &mut remote_response).await;

        assert!(cache_response.is_none());
        assert_eq!(call_context.variables.get(cache_status::VARIABLE).map(String::as_str), Some(cache_status::MISS));

        // Call middleware second, expecting a hit
        let mut cache_response = middleware.on_request(&mut call_context, &mut request).await;
        assert!(cache_response.is_some());
        middleware.on_response(&mut call_context, &request, &mut cache_response).await;

        assert_eq!(call_context.variables.get(cache_status::VARIABLE).map(String::as_str), Some(cache_status::HIT));

        // Wait for 3s, then entry should be stale
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;

        let cache_response = middleware.on_request(&mut call_context, &mut request).await;
        let mut stale_response = None; // Simulate failed fetch
        middleware.on_response(&mut call_context, &request, &mut stale_response).await;

        assert!(cache_response.is_none(), "Expected no response from cache since entry is stale");
        assert!(stale_response.is_some(), "Expected stale response to be returned");
        assert_eq!(call_context.variables.get(cache_status::VARIABLE).map(String::as_str), Some(cache_status::STALE));

        // Call again, but now the remote call is successful, so we should cache the new response and get a miss
        let cache_response = middleware.on_request(&mut call_context, &mut request).await;
        middleware.on_response(&mut call_context, &request, &mut remote_response).await;

        assert!(cache_response.is_none(), "Expected no response from cache since entry is stale");
        assert_eq!(call_context.variables.get(cache_status::VARIABLE).map(String::as_str), Some(cache_status::MISS));
    }

    const TRUNCATED_RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc";

    async fn forward_to(target_host: String) -> Option<Response<BufferedBody>> {
        let mut forward = Forward {
            target_host,
            timeout_seconds: 1,
            ..Default::default()
        };
        forward.init().await;
        let mut request = Request::builder().uri("/file").body(BufferedBody::default()).unwrap();
        forward.on_request(&mut CallContext::default(), &mut request).await
    }

    async fn spawn_upstream<F, Fut>(handle: F) -> String
    where
        F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle(stream).await;
        });
        address
    }

    #[tokio::test]
    async fn forward_returns_none_when_connection_is_refused() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);

        assert!(forward_to(address).await.is_none());
    }

    #[tokio::test]
    async fn forward_returns_none_when_connection_is_closed() {
        let address = spawn_upstream(|stream| async move { drop(stream) }).await;

        assert!(forward_to(address).await.is_none());
    }

    #[tokio::test]
    async fn forward_returns_none_when_body_is_truncated() {
        let address = spawn_upstream(|mut stream| async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer).await;
            stream.write_all(TRUNCATED_RESPONSE).await.unwrap();
        }).await;

        assert!(forward_to(address).await.is_none());
    }

    #[tokio::test]
    async fn forward_returns_none_when_upstream_hangs() {
        let address = spawn_upstream(|stream| async move {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            drop(stream);
        }).await;

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), forward_to(address)).await;

        assert!(result.expect("Forward did not time out").is_none());
    }
}