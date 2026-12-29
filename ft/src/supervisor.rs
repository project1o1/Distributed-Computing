use crate::clock::{now_ns, sleep_ns, Ticker};
use crate::config::*;
use crate::coordinator::{set_nonblocking, EXIT_NO_CHECKPOINT};
use crate::events::{Code, Log};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

pub struct Config {
    pub dir: PathBuf,
    /// Arguments handed to every coordinator start.
    pub coordinator_args: Vec<String>,
}

/// Allows `MAX_RESTARTS` restarts in any `RESTART_WINDOW_NS`.
#[derive(Default)]
pub struct RestartBudget {
    recent: VecDeque<u64>,
}

impl RestartBudget {
    pub fn spend(&mut self, now: u64) -> bool {
        while self.recent.front().is_some_and(|t| now - t >= RESTART_WINDOW_NS) {
            self.recent.pop_front();
        }
        let allowed = self.recent.len() < MAX_RESTARTS;
        if allowed {
            self.recent.push_back(now);
        }
        allowed
    }
}

enum State {
    Starting { since: u64 },
    Running { last_beat: u64 },
}

enum Ended {
    Clean,
    Crash { signal: i32, exit: i32 },
    Hang { silent_ns: u64 },
}

pub fn run(cfg: Config) -> i32 {
    let Ok(mut log) = Log::open(&cfg.dir.join("events.jsonl"), "sup") else { return 1 };
    let mut budget = RestartBudget::default();
    let mut resume = false;
    loop {
        let ended = match spawn(&cfg, resume) {
            Ok(child) => {
                log.emit(Code::SUP_SPAWN, &[("pid", child.id() as u64)]);
                let (ended, ready) = watch(child, &mut log);
                resume |= ready;
                ended
            }
            Err(_) => Ended::Crash { signal: 0, exit: 0 },
        };
        let mut retry_helps = true;
        match ended {
            Ended::Clean => {
                log.emit(Code::SUP_STOPPED, &[]);
                return 0;
            }
            Ended::Crash { signal, exit } => {
                retry_helps = exit != EXIT_NO_CHECKPOINT;
                log.emit(Code::COORD_CRASH, &[("signal", signal as u64), ("exit", exit as u64)]);
            }
            Ended::Hang { silent_ns } => log.emit(Code::COORD_HANG, &[("silent_us", silent_ns / 1000)]),
        }
        if !retry_helps || !budget.spend(now_ns()) {
            safe_mode(&mut log);
        }
    }
}

fn spawn(cfg: &Config, resume: bool) -> io::Result<Child> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("coordinator").args(&cfg.coordinator_args);
    if resume {
        cmd.arg("--resume");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).spawn()
}

/// Returns how the child ended and whether it ever became ready. The child has been reaped by then, so two
/// coordinators never run at the same time.
fn watch(mut child: Child, log: &mut Log) -> (Ended, bool) {
    let mut beats = child.stdout.take().expect("stdout is piped");
    set_nonblocking(&beats);
    let mut state = State::Starting { since: now_ns() };
    let mut ticker = Ticker::new(TICK_NS);
    let mut max_gap = 0;
    let mut buf = [0u8; 256];
    loop {
        let tick = ticker.wait();
        let now = tick.now;
        if let Ok(Some(status)) = child.try_wait() {
            log.emit(Code::SUP_BEAT_GAP, &[("max_us", max_gap / 1000)]);
            let ended = match status.success() {
                true => Ended::Clean,
                false => Ended::Crash {
                    signal: status.signal().unwrap_or(0),
                    exit: status.code().unwrap_or(0),
                },
            };
            return (ended, matches!(state, State::Running { .. }));
        }
        let heard = matches!(beats.read(&mut buf), Ok(n) if n > 0);
        // If this process overslept, the silence it sees may be its own.
        let overslept = tick.gap > HANG_NS / 2;
        let silent = match &mut state {
            State::Starting { .. } if heard => {
                log.emit(Code::SUP_READY, &[]);
                state = State::Running { last_beat: now };
                continue;
            }
            State::Starting { since } => (now - *since).checked_sub(START_NS),
            State::Running { last_beat } => {
                if heard || overslept {
                    max_gap = max_gap.max(now - *last_beat);
                    *last_beat = now;
                }
                (now - *last_beat > HANG_NS).then_some(now - *last_beat)
            }
        };
        if let Some(silent_ns) = silent {
            let _ = child.kill();
            let _ = child.wait();
            return (Ended::Hang { silent_ns }, matches!(state, State::Running { .. }));
        }
    }
}

/// Keeps the coordinator down and the checkpoints untouched until an operator restarts the supervisor.
fn safe_mode(log: &mut Log) -> ! {
    loop {
        log.emit(Code::SAFE_MODE, &[]);
        sleep_ns(1000 * MS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fourth_restart_in_ten_seconds_is_refused() {
        let mut b = RestartBudget::default();
        assert!(b.spend(0) && b.spend(1000 * MS) && b.spend(2000 * MS));
        assert!(!b.spend(9_999 * MS));
        assert!(b.spend(10_000 * MS));
        assert!(!b.spend(10_001 * MS));
    }
}
