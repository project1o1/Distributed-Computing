use std::time::Duration;

/// Monotonic time shared by every process on this host, so timestamps from different processes compare directly.
pub fn now_ns() -> u64 {
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    let rc = unsafe { libc::clock_gettime(CLOCK, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime failed");
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn sleep_ns(ns: u64) {
    std::thread::sleep(Duration::from_nanos(ns));
}

pub struct Tick {
    pub now: u64,
    /// Time since the previous tick started.
    pub gap: u64,
}

/// Fixed-rate schedule on absolute deadlines. A late tick skips the missed slots instead of bursting to catch up.
pub struct Ticker {
    period: u64,
    next: u64,
    last: u64,
}

impl Ticker {
    pub fn new(period: u64) -> Self {
        let now = now_ns();
        Ticker { period, next: now + period, last: now }
    }

    pub fn wait(&mut self) -> Tick {
        let before = now_ns();
        if self.next > before {
            sleep_ns(self.next - before);
        }
        let now = now_ns();
        let gap = now - self.last;
        self.last = now;
        self.next += self.period;
        if self.next <= now {
            self.next = now + self.period;
        }
        Tick { now, gap }
    }
}

pub fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}
