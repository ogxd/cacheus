/// Name of the context variable holding the cache status.
pub const VARIABLE: &str = "$cache_status";
/// Name of the context variable holding the cache status in words.
pub const OUTCOME_VARIABLE: &str = "$cache_outcome";

pub const HIT: &str = "hit";
pub const MISS: &str = "miss";
pub const STALE: &str = "stale";
/// No entry to serve: the last failed response is replayed, the target failed less than the retry delay ago.
pub const DELAYED: &str = "delayed";
/// Another request was already fetching the entry from the target: its response is shared.
pub const COALESCED: &str = "coalesced";
/// The cache middleware was skipped because its `when` was false.
pub const BYPASS: &str = "bypass";
/// No cache middleware ran.
pub const UNKNOWN: &str = "na";

/// A miss whose response was not stored, because its `when` failed on the response.
pub const OUTCOME_NOT_STORED: &str = "fetched from the target, not cached";
/// A miss without any response from the target.
pub const OUTCOME_TARGET_FAILED: &str = "the target failed, not cached";

pub fn outcome(status: &str) -> &'static str {
    match status {
        HIT => "served from cache",
        MISS => "fetched from the target and cached",
        BYPASS => "forwarded without caching",
        STALE => "served stale, the target failed",
        DELAYED => "answered without calling the target, it failed recently",
        COALESCED => "shared the response of a concurrent fetch",
        _ => "not cached",
    }
}
