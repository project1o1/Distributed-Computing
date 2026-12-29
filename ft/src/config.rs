pub const MS: u64 = 1_000_000;

pub const TICK_NS: u64 = 5 * MS;

pub const HEARTBEAT_NS: u64 = 50 * MS;
pub const K_MISSES: u64 = 3;
/// Heartbeats do not renew a lease, so it must outlast the longest task.
pub const LEASE_NS: u64 = 1000 * MS;
pub const MAX_WORK_MS: u64 = LEASE_NS / MS / 2;

pub const CHECKPOINT_NS: u64 = 20 * MS;
pub const CHECKPOINT_STALL_NS: u64 = 2000 * MS;

pub const BEAT_NS: u64 = 20 * MS;
pub const HANG_NS: u64 = 250 * MS;
pub const START_NS: u64 = 3000 * MS;
pub const BIND_RETRY_NS: u64 = 1000 * MS;
pub const MAX_RESTARTS: usize = 3;
pub const RESTART_WINDOW_NS: u64 = 10_000 * MS;

pub const LINK_TIMEOUT_NS: u64 = 500 * MS;
pub const BACKOFF_MIN_NS: u64 = 20 * MS;
pub const BACKOFF_MAX_NS: u64 = 500 * MS;
pub const GIVE_UP_NS: u64 = 30_000 * MS;

pub const MAX_CONNS: usize = 32;
pub const MAX_TASKS: usize = 4096;
pub const OUT_QUEUE_FRAMES: usize = 64;

/// One more heartbeat opportunity, plus four times the worst jitter measured by calibration.
pub fn grace_ns(max_jitter_ns: u64) -> u64 {
    (HEARTBEAT_NS + 4 * max_jitter_ns).div_ceil(MS) * MS
}
