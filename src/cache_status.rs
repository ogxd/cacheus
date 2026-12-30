/// Name of the context variable holding the cache status.
pub const VARIABLE: &str = "$cache_status";

pub const HIT: &str = "hit";
pub const MISS: &str = "miss";
pub const STALE: &str = "stale";
/// No entry to serve: the last failed response is replayed, the target failed less than the retry delay ago.
pub const DELAYED: &str = "delayed";
pub const UNKNOWN: &str = "na";
