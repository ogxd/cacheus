use prometheus::{Counter, CounterVec, Encoder, Gauge, Histogram, HistogramOpts, HistogramVec, Opts, Registry, TextEncoder};

use crate::cache_status;

pub struct Metrics
{
    pub request_duration: HistogramVec,
    pub requests: CounterVec,
    pub connection_reset: Counter,
    #[allow(dead_code)]
    pub cache_entries: Gauge,
    registry: Registry,

    // Pre-resolved metric handles to avoid RwLock + label hashing on the hot path.
    duration_hit: Histogram,
    duration_miss: Histogram,
    duration_stale: Histogram,
    duration_delayed: Histogram,
    duration_coalesced: Histogram,
    duration_bypass: Histogram,
    duration_unknown: Histogram,

    requests_hit_200: Counter,
    requests_miss_200: Counter,
    requests_stale_200: Counter,
    requests_coalesced_200: Counter,
    requests_bypass_200: Counter,
}

impl Metrics
{
    pub fn new() -> Metrics
    {
        let request_duration = HistogramVec::new(
            HistogramOpts::new("cacheus:request_duration_seconds", "Request duration (s)").buckets(vec![
                0.00001, /* 10μs */
                0.00002, 0.00005, 0.0001, /* 100μs */
                0.0002, 0.0005, 0.001, /* 1ms */
                0.002, 0.005, 0.01, /* 10ms */
                0.02, 0.05, 0.1, /* 100ms */
                0.2, 0.5, 1., /* 1s */
                2., 5., 10., /* 10s */
            ]),
            &["cache_status"],
        )
        .unwrap();
        let requests = CounterVec::new(Opts::new("cacheus:requests_total", "Number of cache calls"), &["cache_status", "http_code"]).unwrap();
        let cache_entries = Gauge::with_opts(Opts::new("cacheus:cache_entries_count", "Number of entries in the resident cache")).unwrap();
        let connection_reset = Counter::with_opts(Opts::new("cacheus:connection_reset_total", "Number of connection reset (RST)")).unwrap();
        let registry = Registry::new();

        registry.register(Box::new(request_duration.clone())).unwrap();
        registry.register(Box::new(requests.clone())).unwrap();
        registry.register(Box::new(cache_entries.clone())).unwrap();
        registry.register(Box::new(connection_reset.clone())).unwrap();

        let duration_hit = request_duration.with_label_values(&[cache_status::HIT]);
        let duration_miss = request_duration.with_label_values(&[cache_status::MISS]);
        let duration_stale = request_duration.with_label_values(&[cache_status::STALE]);
        let duration_delayed = request_duration.with_label_values(&[cache_status::DELAYED]);
        let duration_coalesced = request_duration.with_label_values(&[cache_status::COALESCED]);
        let duration_bypass = request_duration.with_label_values(&[cache_status::BYPASS]);
        let duration_unknown = request_duration.with_label_values(&[cache_status::UNKNOWN]);

        let requests_hit_200 = requests.with_label_values(&[cache_status::HIT, "200"]);
        let requests_miss_200 = requests.with_label_values(&[cache_status::MISS, "200"]);
        let requests_stale_200 = requests.with_label_values(&[cache_status::STALE, "200"]);
        let requests_coalesced_200 = requests.with_label_values(&[cache_status::COALESCED, "200"]);
        let requests_bypass_200 = requests.with_label_values(&[cache_status::BYPASS, "200"]);

        Metrics {
            request_duration,
            requests,
            cache_entries,
            connection_reset,
            registry,
            duration_hit,
            duration_miss,
            duration_stale,
            duration_delayed,
            duration_coalesced,
            duration_bypass,
            duration_unknown,
            requests_hit_200,
            requests_miss_200,
            requests_stale_200,
            requests_coalesced_200,
            requests_bypass_200,
        }
    }

    #[inline]
    pub fn observe_request(&self, cache_status: &str, status_code: Option<u16>, duration_secs: f64)
    {
        match cache_status {
            cache_status::HIT => self.duration_hit.observe(duration_secs),
            cache_status::MISS => self.duration_miss.observe(duration_secs),
            cache_status::STALE => self.duration_stale.observe(duration_secs),
            cache_status::DELAYED => self.duration_delayed.observe(duration_secs),
            cache_status::COALESCED => self.duration_coalesced.observe(duration_secs),
            cache_status::BYPASS => self.duration_bypass.observe(duration_secs),
            cache_status::UNKNOWN => self.duration_unknown.observe(duration_secs),
            other => self.request_duration.with_label_values(&[other]).observe(duration_secs),
        }

        match (cache_status, status_code) {
            (cache_status::HIT, Some(200)) => self.requests_hit_200.inc(),
            (cache_status::MISS, Some(200)) => self.requests_miss_200.inc(),
            (cache_status::STALE, Some(200)) => self.requests_stale_200.inc(),
            (cache_status::COALESCED, Some(200)) => self.requests_coalesced_200.inc(),
            (cache_status::BYPASS, Some(200)) => self.requests_bypass_200.inc(),
            (_, Some(code)) => {
                let mut buf = [0u8; 3];
                if (100..=999).contains(&code) {
                    buf[0] = b'0' + (code / 100) as u8;
                    buf[1] = b'0' + ((code / 10) % 10) as u8;
                    buf[2] = b'0' + (code % 10) as u8;
                    let s = std::str::from_utf8(&buf).unwrap();
                    self.requests.with_label_values(&[cache_status, s]).inc();
                } else {
                    self.requests.with_label_values(&[cache_status, &code.to_string()]).inc();
                }
            }
            (_, None) => self.requests.with_label_values(&[cache_status, "error"]).inc(),
        }
    }

    #[inline]
    pub fn local_hit_duration(&self) -> prometheus::local::LocalHistogram
    {
        self.duration_hit.local()
    }

    #[inline]
    pub fn local_hit_200(&self) -> prometheus::local::LocalCounter
    {
        self.requests_hit_200.local()
    }

    #[inline]
    pub fn inc_hit_non_200(&self, status_code: u16)
    {
        let mut buf = [0u8; 3];
        if (100..=999).contains(&status_code) {
            buf[0] = b'0' + (status_code / 100) as u8;
            buf[1] = b'0' + ((status_code / 10) % 10) as u8;
            buf[2] = b'0' + (status_code % 10) as u8;
            let s = std::str::from_utf8(&buf).unwrap();
            self.requests.with_label_values(&[cache_status::HIT, s]).inc();
        } else {
            self.requests.with_label_values(&[cache_status::HIT, &status_code.to_string()]).inc();
        }
    }

    pub fn encode(&self) -> Vec<u8>
    {
        let mut buffer = vec![];
        let encoder = TextEncoder::new();
        let metric_families = self.registry.gather();
        encoder.encode(&metric_families, &mut buffer).unwrap();
        buffer
    }
}
