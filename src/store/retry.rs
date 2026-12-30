use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hyper::Response;

use crate::buffered_body::BufferedBody;

/// Tracks, per key, the last failure: until when the target must not be called again, and the failed response to replay meanwhile.
#[derive(Default)]
pub struct RetryTracker
{
    failures: Mutex<HashMap<u128, Failure>>,
}

struct Failure
{
    retry_after: Instant,
    response: Option<Response<BufferedBody>>,
}

impl RetryTracker
{
    pub fn is_delayed(&self, key: u128) -> bool
    {
        let failures = self.failures.lock().unwrap();
        failures.get(&key).is_some_and(|failure| failure.is_delayed(Instant::now()))
    }

    /// Returns the failed response to replay while the delay runs, if the target answered one.
    pub fn failed_response(&self, key: u128) -> Option<Response<BufferedBody>>
    {
        let failures = self.failures.lock().unwrap();
        failures.get(&key).filter(|failure| failure.is_delayed(Instant::now())).and_then(|failure| failure.response.clone())
    }

    /// Delays the next call to the target for this key and keeps the failed response, if any, for that delay.
    pub fn record_failure(&self, key: u128, retry_delay: Duration, response: Option<Response<BufferedBody>>)
    {
        if retry_delay.is_zero() {
            return;
        }
        self.failures.lock().unwrap().insert(key, Failure { retry_after: Instant::now() + retry_delay, response });
    }

    pub fn clear(&self, key: u128)
    {
        self.failures.lock().unwrap().remove(&key);
    }
}

impl Failure
{
    fn is_delayed(&self, now: Instant) -> bool
    {
        now < self.retry_after
    }
}

#[cfg(test)]
mod tests
{
    use super::*;

    const RETRY_DELAY: Duration = Duration::from_secs(60);

    fn failed_response() -> Response<BufferedBody>
    {
        Response::builder().status(503).body(BufferedBody::from_body(b"unavailable")).unwrap()
    }

    #[test]
    fn failure_delays_the_next_attempt()
    {
        let tracker = RetryTracker::default();

        tracker.record_failure(1, RETRY_DELAY, None);

        assert!(tracker.is_delayed(1));
        assert!(!tracker.is_delayed(2));
        assert!(tracker.failed_response(1).is_none());
    }

    #[test]
    fn failed_response_is_replayed_during_the_delay()
    {
        let tracker = RetryTracker::default();

        tracker.record_failure(1, RETRY_DELAY, Some(failed_response()));

        let replayed = tracker.failed_response(1).unwrap();
        assert_eq!(replayed.status(), 503);
        assert_eq!(replayed.body().body_bytes(), b"unavailable");
    }

    #[test]
    fn clear_allows_the_next_attempt()
    {
        let tracker = RetryTracker::default();
        tracker.record_failure(1, RETRY_DELAY, Some(failed_response()));

        tracker.clear(1);

        assert!(!tracker.is_delayed(1));
        assert!(tracker.failed_response(1).is_none());
    }

    #[test]
    fn failure_without_retry_delay_does_not_delay()
    {
        let tracker = RetryTracker::default();

        tracker.record_failure(1, Duration::ZERO, Some(failed_response()));

        assert!(!tracker.is_delayed(1));
    }

    #[test]
    fn retry_is_allowed_once_the_delay_is_over()
    {
        let tracker = RetryTracker::default();

        tracker.record_failure(1, Duration::from_millis(10), Some(failed_response()));
        std::thread::sleep(Duration::from_millis(20));

        assert!(!tracker.is_delayed(1));
        assert!(tracker.failed_response(1).is_none());
    }
}
