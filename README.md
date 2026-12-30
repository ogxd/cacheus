# Cacheus

[![CI](https://github.com/ogxd/cacheus/actions/workflows/on-commit.yml/badge.svg)](https://github.com/ogxd/cacheus/actions/workflows/on-commit.yml)
[![Container](https://img.shields.io/badge/ghcr.io-ogxd%2Fcacheus-2496ED?logo=docker&logoColor=white)](https://github.com/ogxd/cacheus/pkgs/container/cacheus)

**A fast, content-agnostic, read-through caching proxy written in Rust.**

Drop Cacheus in front of any HTTP/1.1, HTTP/2, or unary gRPC service to cache responses transparently and shield upstreams from traffic spikes — with zero client-side changes.

---

## Features

- **Multi-protocol & content-agnostic** — Proxies and caches HTTP/1.1, HTTP/2, and unary gRPC payloads of any format (JSON, HTML, protobuf, or large binary artifacts) with zero-copy shared response bodies.
- **In-memory & persistent hybrid storage** — Size-bounded in-memory LRU keyed with 128-bit `gxhash`, optionally backed by a file-per-entry disk store (`hybrid`) so cached artifacts survive restarts.
- **Upstream resilience** — Serves stale entries automatically on upstream failures or timeouts, backs off retrying failing targets (`retry_delay_seconds`), and deduplicates concurrent misses (`coalesce_misses`).
- **Composable middleware pipeline** — Chain caching, forwarding, request blocking, response header injection, JSON body rewriting, and structured logging with wildcard conditions and template variables.
- **Built-in observability** — Exposes Prometheus metrics and a dedicated healthcheck endpoint out of the box.

## Benchmarks

Benchmarked locally against **HAProxy 3.5.2** and **Nginx 1.31.11** on an Apple M5 Pro (macOS, loopback) using [`oha`](https://github.com/hatoo/oha): `100` concurrent HTTP/1.1 keep-alive connections for `10s` (after warmup), `1` worker thread/process per proxy (so single-core proxy speed isn't masked by the macOS loopback ceiling), `100%` verified cache hit rate, `0` errors.

| Workload | Proxy | Throughput | Avg | P50 | P95 | P99 |
|---|---|---:|---:|---:|---:|---:|
| **11 B** | **Cacheus** | **181.5k req/s** | **0.55 ms** | **0.53 ms** | **0.75 ms** | **0.89 ms** |
| | HAProxy 3.5.2 | 124.7k req/s | 0.80 ms | 0.71 ms | 1.31 ms | 1.64 ms |
| | Nginx 1.31.11 | 117.6k req/s | 0.85 ms | 0.81 ms | 1.17 ms | 1.41 ms |
| **10 KiB** | **Cacheus** | **166.5k req/s** | **0.60 ms** | **0.57 ms** | **0.87 ms** | **1.00 ms** |
| | Nginx 1.31.11 | 113.6k req/s | 0.88 ms | 0.84 ms | 1.22 ms | 1.45 ms |
| | HAProxy 3.5.2 | 104.6k req/s | 0.96 ms | 0.86 ms | 1.53 ms | 1.79 ms |
| **100 KiB** | **Cacheus** | **88.6k req/s** | **1.13 ms** | **1.07 ms** | **1.60 ms** | **1.93 ms** |
| | Nginx 1.31.11 | 77.5k req/s | 1.29 ms | 1.22 ms | 1.75 ms | 2.08 ms |
| | HAProxy 3.5.2 | 25.9k req/s | 3.85 ms | 3.66 ms | 5.47 ms | 6.31 ms |
| **1,000 × 1 KiB** | **Cacheus** | **167.5k req/s** | **0.60 ms** | **0.57 ms** | **0.86 ms** | **0.99 ms** |
| | HAProxy 3.5.2 | 143.4k req/s | 0.70 ms | 0.66 ms | 1.01 ms | 1.26 ms |
| | Nginx 1.31.11 | 102.6k req/s | 0.97 ms | 0.90 ms | 1.41 ms | 1.79 ms |

Cacheus finishes **#1 across every workload and latency percentile** — **+46% to 3.4× faster than HAProxy** and **+14% to +63% faster than tuned Nginx**, sustaining **~9.1 GB/s** on a single core for 100 KiB responses (and also leading every workload on 2 workers).

> **Setup:** Cacheus (`in_memory` with pre-serialized HTTP/1.1 wire cache), HAProxy (`cache`, `nbthread 1`), and Nginx (`proxy_cache` + `open_file_cache` + `sendfile`, `worker_processes 1`, `access_log off`) all cached the same HTTP/1.1 upstream with `Cache-Control: public, max-age=600`. Reference comparison configs live in [`benches/comparisons/cache/`](benches/comparisons/cache/).

## Quick Start

Create a minimal `cacheus.yml`:

```yaml
listening_port: 3001

middlewares:
  - add_response_header:
      name: x-cache-status
      value: '$cache_status'
  - use_cache:
      cache_name: default
      coalesce_misses: true
      when:
        status_code_is: 200
  - forward_request:
      target_host: example.com
      scheme: https

caches:
  - in_memory:
      name: default
      memory_size_bytes: 134217728 # 128 MiB
      ttl_seconds: 60
      hash_body: false
```

Run Cacheus with Docker (multi-arch `linux/amd64` and `linux/arm64`):

```bash
docker run --rm \
  -p 3001:3001 -p 8000:8000 -p 8001:8001 \
  -v "$(pwd)/cacheus.yml:/etc/cacheus.yml:ro" \
  ghcr.io/ogxd/cacheus:latest
```

Test a cache miss followed by a cache hit:

```bash
curl -sI http://127.0.0.1:3001/ | grep -i x-cache-status
# x-cache-status: miss

curl -sI http://127.0.0.1:3001/ | grep -i x-cache-status
# x-cache-status: hit
```

## Configuration

Cacheus reads its YAML configuration from `/etc/cacheus.yml`.

### Server Options

| Field | Default | Description |
|---|---:|---|
| `listening_port` | `3001` | Main proxy port |
| `prometheus_port` | `8000` | Prometheus `/metrics` port |
| `healthcheck_port` | `8001` | Healthcheck endpoint port (`200 OK`) |
| `http2_only` | `false` | Require HTTP/2 on incoming connections |
| `minimum_log_level` | `info` | Minimum log verbosity (`error`, `warn`, `info`, `debug`, `trace`) |

### Full Example

Middlewares execute in order on incoming requests until one produces a response, then unwind in reverse order on the response (so `log` and `add_response_header` placed before `use_cache` run on hits, misses, and fallbacks alike):

```yaml
listening_port: 3001
prometheus_port: 8000
healthcheck_port: 8001
minimum_log_level: info

middlewares:
  - log:
      level: info
      when:
        not:
          path_contains: '*latest.json*'
      value: '$method $path_decoded: $cache_outcome, $status, $body_size in $duration_ms ms'

  - add_response_header:
      name: x-cache-status
      value: '$cache_status'

  - block_request:
      status_code: 403
      when:
        not:
          path_contains: '*download*'

  - use_cache:
      cache_name: persisted_files
      coalesce_misses: true      # Deduplicate concurrent misses on the same key (default: false)
      retry_delay_seconds: 60    # Backoff window after upstream failures (default: 60)
      when:
        status_code_is: 200

  - forward_request:
      target_host: example.com
      scheme: https
      max_redirects: 3           # Set 0 to disable redirects (default: 3)
      connect_timeout_seconds: 5 # Default: 5
      timeout_seconds: 60        # Default: 60

caches:
  - in_memory:
      name: memory_only
      memory_size_bytes: 134217728
      ttl_seconds: 60
      hash_path: true
      hash_query: true
      hash_body: false

  # Writes each entry to a file under `path` so cached data survives restarts.
  # Expired entries are still served as stale if the upstream fails.
  - hybrid:
      name: persisted_files
      path: /var/cache/cacheus
      memory_size_bytes: 268435456
      disk_size_bytes: 1073741824
      ttl_seconds: 86400
      hash_path: true
      hash_query: true
      hash_body: false
```

### Middlewares

| Middleware | Description |
|---|---|
| `use_cache` | Reads from and writes to a named cache. Supports stale-on-error fallback, failure backoff (`retry_delay_seconds`), and single-flight miss deduplication (`coalesce_misses`). |
| `forward_request` | Forwards to `target_host` (or the per-request `x-target-host` header). Supports `scheme`, `max_redirects`, `connect_timeout_seconds`, `timeout_seconds`, `enforce_http`, `enforce_http2`, and `use_nagle`. |
| `block_request` | Rejects matching requests with `status_code` (default `403`). |
| `add_response_header` | Adds a response header (`name`, `value`), expanding template variables. |
| `replace_response_body` | Replaces substrings (`find`, `replacement`) in JSON responses and updates `Content-Length`. |
| `log` | Logs a formatted line (`level`, `value`) once the response is known. |

### Conditions (`when`)

Every middleware accepts an optional `when` condition:

- `path_contains: '*pattern*'` — wildcard match (`*`) against the request path and query
- `header_exists: 'authorization'` — true if the request header is present
- `status_code_is: 200` — true if the response status matches
- `all: [...]`, `any: [...]`, `not: { ... }` — logical combinators

### Template Variables

`log` and `add_response_header` values expand `$name` or `${name}` (longest variable name wins; unknown or unset values render as `-`).

| Variable | Value |
|---|---|
| `$method`, `$host` | HTTP method and host from the request |
| `$path` | Request path and query as received |
| `$path_decoded` | Percent-decoded path and query (`models%2Fb` → `models/b`) |
| `$status` | Response HTTP status code, or `none` |
| `$body_bytes` | Response body length in bytes |
| `$body_size` | Human-readable response size (`812 B`, `3.4 KiB`, `117.0 MiB`) |
| `$duration_ms` | Elapsed request duration in milliseconds |
| `$cache_status` | `hit`, `miss`, `stale`, `delayed`, `coalesced`, `bypass`, or `na` (also used as the Prometheus label) |
| `$cache_outcome` | Human-readable cache result (e.g. `served from cache`, `fetched from the target, not cached`) |
| `$forward_target` | Full URL the request was forwarded to |

### Observability

Prometheus metrics are served on `prometheus_port` (default `:8000`):

- `cacheus:requests_total{cache_status, http_code}` — total requests processed
- `cacheus:request_duration_seconds{cache_status}` — request latency histogram
- `cacheus:cache_entries_count` — resident cache entries
- `cacheus:connection_reset_total` — upstream connection resets

A liveness probe is served on `healthcheck_port` (default `:8001`).

## Examples

Runnable configurations and load-testing scripts are available under [`examples/`](examples/):

- [`hello`](examples/hello/) — basic HTTP caching with a k6 script
- [`hello_grpc`](examples/hello_grpc/) — unary gRPC caching over HTTP/2
- [`download`](examples/download/) — caching large binary payloads
- [`nuget_cache`](examples/nuget_cache/) — caching proxy for a NuGet package registry
