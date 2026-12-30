# Cacheus

```
⚠️ This is a work in progress. The API and features are subject to change.
```

Cacheus is a blazingly fast and ultra-efficient multi-protocol read-through caching proxy. Placed in front of backend services, Cacheus will cache responses and dramatically reduce the load, without involving any changes on the client side, unlike other caching solutions.
- **Multi-protocol**: Cacheus has no API. It simply supports HTTP/1.1 and HTTP/2, including everything based on (such as unary gRPC). Just point your client to Cacheus, and it will take care of the rest.
- **Content-agnostic**: Cacheus does not care about the content of the responses, it will cache anything. Whether it's JSON, XML, HTML, or even binary data like protobuf encoded messages, Cacheus will cache it.
- **Read-through caching**: In case of a cache miss, Cacheus will transparently forward the request to the backend service, cache the response, and return it to the client. This removes the need for handling cache misses in the client, and makes Cacheus a drop-in solution.
- **Blazingly fast**: Cacheus uses a mixture of the best algorithms and data structures (gxhash for high throughput, in-memory sharded cache for improved concurrency, arena-based linked list for memory-efficient LRU, ...) to provide the best performance possible. This makes Cacheus so fast that it will consume orders of magnitude less resources than the services it's caching, making a real difference.

## Usage

Here is an example configuration file for Cacheus:
```yaml
listening_port: 3001
prometheus_port: 8081
https: false
http2: false
minimum_log_level: info

# Middlewares are applied in the order they are defined.
middlewares:
  - log:
      # Logs once the response is known, so `when` can test it. Variables are listed below.
      level: info
      when:
        not:
          path_contains: '*latest.json*'
      # GET /o/models/b/p.bin?alt=media: served from cache, 200, 117.0 MiB in 340 ms
      value: '$method $path_decoded: $cache_outcome, $status, $body_size in $duration_ms ms'
  - block_request:
      # Every middleware can have conditions.
      # If conditions are met, the middleware will apply its logic, otherwise it will just hand the request to the next middleware.
      when: 
        not:
          path_contains: '*download'
  - use_cache:
      # Will lookup in the cache and return it when cache hit.
      # Will store the response in the cache when cache miss.
      cache_name: files
      # Concurrent misses on the same key wait for the first one's response instead of each calling the target. Default: false.
      coalesce_misses: true
      # After the target fails, the target is not called again for this delay: the expired entry is served, or the failed response when there is none. Default: 60.
      retry_delay_seconds: 60
  - forward_request:
      # Finally forward the request to the target service.
      # Happens unless the request was blocked or cached in a previous middleware.
      target_host: google.com

# We can define multiple caches and of different types.
caches:
  - in_memory:
      name: files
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

Call google.com through Cacheus:
```bash
# todo
```

## Todo

- [x] Setup a way to test Cacheus against various targets
- [x] Support HTTP/1.1
- [x] Support HTTP/2
- [x] Support https
- [x] Properly route
- [x] Add basic logging
- [x] Expose prometheus metrics
- [x] Setup and run benchmarks
- [x] Setup CI
- [x] Implement arena-based linked list
- [x] Implement LRU cache
- [x] Implement probatory LRU cache
- [x] Implemented in-memory sharding
- [x] Use gxhash for sharding and keying
- [x] Implement actual caching in Cacheus
- [ ] Design hot keys cluster sharing
- [x] Find out how Cacheus will know service to reach
- [x] Find out how to configure service
- [ ] Experiment with bytedance/monoio
- [x] Modular configuration based on middlewares
- [ ] Sequence diagram generation from configuration
- [ ] Dynamic configuration reloading
- [ ] Benchmark against nginx, traefik, envoy, etc.

