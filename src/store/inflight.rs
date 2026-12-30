use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hyper::Response;
use tokio::sync::watch;

use crate::buffered_body::BufferedBody;

/// None until the fetch ends, then the response it ended with, if any.
type Outcome = Option<Option<Response<BufferedBody>>>;

/// Tracks, per key, the request fetching it from the target, so that concurrent misses wait for its response instead of fetching it again.
#[derive(Default)]
pub struct InflightTracker
{
    fetches: Arc<Mutex<HashMap<u128, Fetch>>>,
    next_id: AtomicU64,
}

struct Fetch
{
    id: u64,
    sender: watch::Sender<Outcome>,
}

pub enum Join
{
    /// No fetch was running: this request fetches, and publishes its response through the guard.
    Leader(FetchGuard),
    /// Another request is fetching: wait for its response.
    Follower(watch::Receiver<Outcome>),
}

/// Held by the fetching request. Dropping it without publishing, for instance when the client disconnects, releases the followers with no response.
pub struct FetchGuard
{
    fetches: Arc<Mutex<HashMap<u128, Fetch>>>,
    key: u128,
    id: u64,
}

impl InflightTracker
{
    pub fn join(&self, key: u128) -> Join
    {
        let mut fetches = self.fetches.lock().unwrap();
        if let Some(fetch) = fetches.get(&key) {
            return Join::Follower(fetch.sender.subscribe());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        fetches.insert(key, Fetch { id, sender: watch::channel(None).0 });
        Join::Leader(FetchGuard { fetches: self.fetches.clone(), key, id })
    }
}

/// Returns the response the fetch ended with, or None when it ended without one or was abandoned.
pub async fn wait(mut receiver: watch::Receiver<Outcome>) -> Option<Response<BufferedBody>>
{
    receiver.wait_for(Option::is_some).await.ok().and_then(|outcome| outcome.clone().flatten())
}

impl FetchGuard
{
    pub fn publish(self, response: Option<Response<BufferedBody>>)
    {
        if let Some(fetch) = self.fetches.lock().unwrap().get(&self.key).filter(|fetch| fetch.id == self.id) {
            fetch.sender.send_replace(Some(response));
        }
    }
}

impl Drop for FetchGuard
{
    fn drop(&mut self)
    {
        let mut fetches = self.fetches.lock().unwrap();
        if fetches.get(&self.key).is_some_and(|fetch| fetch.id == self.id) {
            fetches.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests
{
    use super::*;

    fn response() -> Response<BufferedBody>
    {
        Response::builder().status(200).body(BufferedBody::from_body(b"fetched")).unwrap()
    }

    fn leader(join: Join) -> FetchGuard
    {
        match join {
            Join::Leader(guard) => guard,
            Join::Follower(_) => panic!("Expected to lead the fetch"),
        }
    }

    fn follower(join: Join) -> watch::Receiver<Outcome>
    {
        match join {
            Join::Follower(receiver) => receiver,
            Join::Leader(_) => panic!("Expected to follow the fetch"),
        }
    }

    #[tokio::test]
    async fn followers_get_the_published_response()
    {
        let tracker = InflightTracker::default();
        let guard = leader(tracker.join(1));
        let first = tokio::spawn(wait(follower(tracker.join(1))));
        let second = tokio::spawn(wait(follower(tracker.join(1))));

        guard.publish(Some(response()));

        assert_eq!(first.await.unwrap().unwrap().body().body_bytes(), b"fetched");
        assert_eq!(second.await.unwrap().unwrap().body().body_bytes(), b"fetched");
    }

    #[tokio::test]
    async fn abandoned_fetch_releases_followers_without_response()
    {
        let tracker = InflightTracker::default();
        let guard = leader(tracker.join(1));
        let waiting = tokio::spawn(wait(follower(tracker.join(1))));

        drop(guard);

        assert!(waiting.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn next_request_leads_once_the_fetch_is_over()
    {
        let tracker = InflightTracker::default();
        leader(tracker.join(1)).publish(Some(response()));

        leader(tracker.join(1));
    }

    #[tokio::test]
    async fn keys_are_fetched_independently()
    {
        let tracker = InflightTracker::default();
        let _first = leader(tracker.join(1));

        leader(tracker.join(2));
    }
}
