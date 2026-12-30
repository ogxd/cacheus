use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static CACHED_EPOCH: AtomicU64 = AtomicU64::new(0);
static STARTED: OnceLock<()> = OnceLock::new();

fn system_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Returns the current Unix timestamp in seconds with ~50 ms granularity,
/// avoiding a clock syscall on every request.
#[inline]
pub fn now_epoch_secs() -> u64 {
    let cached = CACHED_EPOCH.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let now = system_epoch_secs();
    CACHED_EPOCH.store(now, Ordering::Relaxed);
    STARTED.get_or_init(|| {
        std::thread::Builder::new()
            .name("cacheus-clock".to_string())
            .spawn(|| loop {
                std::thread::sleep(Duration::from_millis(50));
                CACHED_EPOCH.store(system_epoch_secs(), Ordering::Relaxed);
            })
            .ok();
    });
    now
}
