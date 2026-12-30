# Cacheus

> **Note:** Cacheus is under active development. Configuration keys and features may evolve between releases.

Cacheus is a fast, lightweight, multi-protocol read-through caching proxy written in Rust. Placed in front of backend services, Cacheus caches responses transparently and reduces upstream load without requiring any client-side changes.

- **Multi-protocol**: Supports HTTP/1.1 and HTTP/2, including unary gRPC, with no custom API — point your client at Cacheus and it handles the rest.
- **Content-agnostic & zero-copy**: Caches any response payload (JSON, HTML, protobuf, large binary artifacts) and shares buffered bodies across requests without copying.
- **Read-through & resilient**: Transparently forwards cache misses, serves stale entries when upstreams fail, throttles failing targets via `retry_delay_seconds`, and optionally deduplicates concurrent misses with `coalesce_misses`.
- **In-memory & hybrid disk persistence**: Size-bounded in-memory LRU with 128-bit `gxhash` keying, optionally backed by a file-per-entry disk store (`hybrid`) so cached entries survive restarts.
- **Modular middleware pipeline**: Composable request/response middlewares (`use_cache`, `forward_request`, `block_request`, `add_response_header`, `replace_response_body`, `log`) with wildcard conditions and template variables.
- **Observable**: Built-in Prometheus metrics and healthcheck endpoints.

## Benchmarks

Cacheus was benchmarked against **HAProxy** and **Nginx** on a simple HTTP caching workload using [k6](https://k6.io/) (`ramping-arrival-rate` from 100 req/s to 20,000 req/s over 5 minutes against a local `hashicorp/http-echo` backend, with each proxy container limited to `2 CPUs` in Docker).

| Proxy | Peak Throughput | Avg. Throughput | Total Requests | HTTP Failures | Avg. Latency | P95 Latency | Max Latency | Full Report |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **Cacheus** | **19.1k req/s** | **9,825 req/s** | **2,957,245** | **0 (0%)** | 163 ms | 598 ms | 2 s | [report.pdf](benches/comparisons/cache/baseline/report.pdf) |
| **HAProxy**\* | 9.53k req/s | 6,491 req/s | 1,953,744 | 0 (0%) | 10.1 ms | 20.7 ms | 141 ms | [report.pdf](benches/comparisons/cache/haproxy/report.pdf) |
| **Nginx** | 5.77k req/s | 2,913 req/s | 929,270 | 53,827 (6%) | 1.13 s | 4.82 s | 35 s | [report.pdf](benches/comparisons/cache/nginx/report.pdf) |

**Key takeaways & methodology notes:**
- Cacheus reached **~2× HAProxy's** and **~3.3× Nginx's** peak throughput with **0 failed requests**.
- \*HAProxy was run with `preAllocatedVUs: 100` (vs. `10,000` VUs for Cacheus and Nginx), which caps concurrent in-flight requests once HAProxy saturates around ~9.5k req/s and keeps queued latency lower.
- Nginx was configured with `worker_processes 1` and its standard disk-backed `proxy_cache_path` (whereas Cacheus and HAProxy served from memory).
- All Docker Compose files, proxy configurations, k6 scripts, and PDF reports are available under [`benches/comparisons/cache/`](benches/comparisons/cache/).

## Usage

### Configuration

Cacheus reads its YAML configuration from `/etc/cacheus.yml`:

```yaml
listening_port: 3001
prometheus_port: 8000
healthcheck_port: 8001
http2_only: false
minimum_log_level: info

# Middlewares are applied in the order they are defined on requests,
# and in reverse order on responses.
middlewares:
  - log:
      # Logs once the response is known, so `when` can test response fields too.
      level: info
      when:
        not:
          path_contains: '*latest.json*'
      # GET /o/models/b/p.bin?alt=media: served from cache, 200, 117.0 MiB in 340 ms
      value: '$method $path_decoded: $cache_outcome, $status, $body_size in $duration_ms ms'
  - add_response_header:
      name: x-cache-status
      value: '$cache_status'
  - block_request:
      # Every middleware supports optional `when` conditions.
      status_code: 403
      when:
        not:
          path_contains: '*download*'
  - use_cache:
      # Looks up the cache on request and stores the response on miss.
      cache_name: files
      # Concurrent misses on the same key wait for the first one's response instead of each calling the target. Default: false.
      coalesce_misses: true
      # After the target fails, the target is not called again for this delay:
      # the expired entry is served, or the failed response when there is none. Default: 60.
      retry_delay_seconds: 60
      when:
        status_code_is: 200
  - forward_request:
      # Forwards the request to the target service unless already answered by an earlier middleware.
      target_host: example.com
      scheme: https
      max_redirects: 3
      connect_timeout_seconds: 5
      timeout_seconds: 60

# Multiple caches of different types can be declared.
caches:
  - in_memory:
      name: files
      memory_size_bytes: 134217728 # 128 MiB (default)
      ttl_seconds: 60
      hash_path: true
      hash_query: true
      hash_body: false
  # Also writes each entry to a file under `path`, so the cache survives a restart when `path` is a persistent volume.
  # A stale entry is still served when the target fails.
  - hybrid:
      name: persisted_files
      path: /var/cache/cacheus
      memory_size_bytes: 268435456
      disk_size_bytes: 1073741824
      ttl_seconds: 86400
```

### Running with Docker

```bash
docker run --rm \
  -p 3001:3001 -p 8000:8000 -p 8001:8001 \
  -v "$(pwd)/cacheus.yml:/etc/cacheus.yml:ro" \
  ghcr.io/ogxd/cacheus:latest
```

Send a request through Cacheus:

```bash
curl -i http://127.0.0.1:3001/
```

### Middlewares

| Middleware | Description | Key Options (Defaults) |
|---|---|---|
| `use_cache` | Reads from and writes to a named cache, with stale-on-error fallback, retry backoff, and optional miss coalescing | `cache_name`, `retry_delay_seconds` (`60`), `coalesce_misses` (`false`), `when` |
| `forward_request` | Forwards the request to `target_host` (or the `x-target-host` request header) | `target_host`, `scheme` (`http`), `max_redirects` (`3`), `connect_timeout_seconds` (`5`), `timeout_seconds` (`60`), `enforce_http` (`false`), `enforce_http2` (`false`), `use_nagle` (`false`), `when` |
| `block_request` | Short-circuits matching requests with a configured HTTP status | `status_code` (`403`), `when` |
| `add_response_header` | Sets a response header; supports template variables in `value` | `name`, `value`, `when` |
| `replace_response_body` | Replaces substrings in JSON response bodies and updates `Content-Length` | `find`, `replacement`, `when` |
| `log` | Emits a log line once the response is known; supports template variables in `value` | `level`, `value`, `when` |

### Conditions (`when`)

Every middleware accepts an optional `when` condition:
- `path_contains: '*pattern*'` — wildcard match (`*`) against request path and query
- `header_exists: 'authorization'` — checks whether a request header is present
- `status_code_is: 200` — checks the response HTTP status code
- `all: [...]`, `any: [...]`, `not: { ... }` — boolean combinators

### Variables

`log` and `add_response_header` values can use `$name` or `${name}`. The longest name wins, so `$path_decoded` is not read as `$path`, and an unknown or unset variable renders `-`.

| Variable | Value |
|---|---|
| `$method`, `$host` | from the request |
| `$path` | path and query as received |
| `$path_decoded` | the same, percent-decoded: `models%2Fb` reads `models/b` |
| `$status` | HTTP code of the response, or `none` |
| `$body_bytes` | response body length in bytes |
| `$body_size` | the same in binary units: `812 B`, `3.4 KiB`, `117.0 MiB` |
| `$duration_ms` | milliseconds since the request arrived |
| `$cache_status` | `hit`, `miss`, `stale`, `delayed`, `coalesced` (waited for a concurrent fetch of the same key, with `coalesce_misses`), `bypass` (the cache's `when` was false) or `na` (no cache ran); also the Prometheus label |
| `$cache_outcome` | `$cache_status` in words, e.g. `served from cache`, or `fetched from the target, not cached` when a miss is not stored |
| `$forward_target` | URL the request was forwarded to |

### Observability

- **Prometheus metrics** (default `:8000`):
  - `cacheus:requests_total{cache_status, http_code}`
  - `cacheus:request_duration_seconds{cache_status}`
  - `cacheus:cache_entries_count`
  - `cacheus:connection_reset_total`
- **Healthcheck** (default `:8001`): returns `200 OK` when the server is running.

### Examples

See [`examples/`](examples/) for complete setups including HTTP (`hello`), gRPC (`hello_grpc`), large downloads (`download`), and NuGet registry caching (`nuget_cache`).

## Todo

- [x] Setup a way to test Cacheus against various targets
- [x] Support HTTP/1.1
- [x] Support HTTP/2
- [x] Support HTTPS
- [x] Properly route
- [x] Add structured logging & template variables
- [x] Expose Prometheus metrics
- [x] Setup and run benchmarks (against HAProxy and Nginx)
- [x] Setup CI
- [x] Implement LRU cache & persistent hybrid disk store
- [x] Use `gxhash` for keying
- [x] Implement stale-on-error, retry backoff, and miss coalescing
- [x] Modular configuration based on middlewares
- [ ] Design hot keys cluster sharing
- [ ] Experiment with `bytedance/monoio`
- [ ] Sequence diagram generation from configuration
- [ ] Dynamic configuration reloading
- [ ] Benchmark against Traefik, Envoy, Varnish, etc.
