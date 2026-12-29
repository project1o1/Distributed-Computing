use crate::clock::{now_ns, splitmix, Ticker};
use crate::config::*;
use crate::events::{Code, Log};
use crate::wire::{Conn, Frame, Kind};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::sync_channel;
use std::time::Duration;

pub struct Config {
    pub id: u32,
    pub port: u16,
    pub dir: PathBuf,
}

/// Stand-in for rendering one frame. Deterministic, so running a task twice gives the same value.
pub fn compute(task: u32) -> u64 {
    let mut state = task as u64;
    (0..1000).fold(0, |acc, _| acc ^ splitmix(&mut state))
}

enum Link {
    Down { retry_at: u64 },
    Greeting { conn: Conn, last_heard: u64 },
    Up { conn: Conn, last_heard: u64 },
}

/// The one task this worker owns, from assignment until the coordinator acknowledges or rejects it.
#[derive(Clone, Copy)]
struct Held {
    task: u32,
    token: u64,
    value: Option<u64>,
}

pub struct Backoff {
    attempt: u32,
    rng: u64,
}

impl Backoff {
    pub fn new(seed: u64) -> Self {
        Backoff { attempt: 0, rng: seed }
    }

    /// Doubles from the minimum to the maximum, then takes 75% to 125% of it so workers do not reconnect in step.
    pub fn next_delay(&mut self) -> u64 {
        let base = (BACKOFF_MIN_NS << self.attempt.min(16)).min(BACKOFF_MAX_NS);
        self.attempt += 1;
        base * 3 / 4 + splitmix(&mut self.rng) % (base / 2)
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

pub fn run(cfg: Config) -> i32 {
    let Ok(mut log) = Log::open(&cfg.dir.join("events.jsonl"), "worker") else { return 1 };
    let incarnation = now_ns() ^ ((std::process::id() as u64) << 48);
    let id = cfg.id;
    let addr = SocketAddr::from(([127, 0, 0, 1], cfg.port));
    let (jobs, inbox) = sync_channel::<Frame>(1);
    let (outbox, results) = sync_channel::<(u64, u64)>(1);
    // Compute has its own thread so that a long task cannot starve heartbeats. The lease deadline covers a stuck task.
    std::thread::spawn(move || {
        for job in inbox {
            std::thread::sleep(Duration::from_millis(job.value));
            if outbox.send((job.token, compute(job.task))).is_err() {
                break;
            }
        }
    });

    let frame = |kind, held: Option<Held>, value| Frame {
        kind,
        node: id,
        task: held.map_or(0, |h| h.task),
        token: held.map_or(0, |h| h.token),
        value,
    };
    let mut backoff = Backoff::new(incarnation);
    let mut held: Option<Held> = None;
    let mut link = Link::Down { retry_at: 0 };
    let mut next_beat = 0;
    let mut last_up = now_ns();
    let mut ticker = Ticker::new(TICK_NS);
    loop {
        let tick = ticker.wait();
        let now = tick.now;
        if tick.gap > LINK_TIMEOUT_NS {
            last_up += tick.gap;
        }
        if matches!(link, Link::Up { .. }) {
            last_up = now;
        } else if now.saturating_sub(last_up) > GIVE_UP_NS {
            log.emit(Code::GAVE_UP, &[("node", id as u64)]);
            return 1;
        }

        let mut finished = None;
        if let Ok((token, value)) = results.try_recv() {
            if let Some(h) = held.as_mut().filter(|h| h.token == token) {
                h.value = Some(value);
                finished = Some(value);
            }
        }

        link = match link {
            Link::Down { retry_at } if now < retry_at => Link::Down { retry_at },
            Link::Down { .. } => {
                let conn = TcpStream::connect_timeout(&addr, Duration::from_millis(100)).and_then(Conn::new);
                match conn {
                    Ok(mut conn) => {
                        let _ = conn.queue(frame(Kind::Hello, held, incarnation));
                        let _ = conn.flush();
                        Link::Greeting { conn, last_heard: now }
                    }
                    Err(_) => Link::Down { retry_at: now + backoff.next_delay() },
                }
            }
            Link::Greeting { mut conn, last_heard } => {
                let (frames, error) = conn.poll();
                if frames.first().is_some_and(|f| f.kind == Kind::Welcome) {
                    backoff.reset();
                    next_beat = now;
                    log.emit(Code::LINK_UP, &[("node", id as u64)]);
                    if let Some(Held { value: Some(value), .. }) = held {
                        let _ = conn.queue(frame(Kind::Result, held, value));
                    }
                    for f in &frames[1..] {
                        if f.kind == Kind::Shutdown {
                            return 0;
                        }
                        receive(*f, &mut held, &jobs, &mut log);
                    }
                    Link::Up { conn, last_heard: now }
                } else if error.is_some() || now - last_heard > LINK_TIMEOUT_NS {
                    Link::Down { retry_at: now + backoff.next_delay() }
                } else {
                    Link::Greeting { conn, last_heard }
                }
            }
            Link::Up { mut conn, mut last_heard } => {
                // After a stall such as SIGSTOP the socket gets a fresh chance before it is judged silent.
                if tick.gap > HEARTBEAT_NS {
                    last_heard = now;
                }
                let (frames, error) = conn.poll();
                let mut broken = error.is_some();
                for f in frames {
                    last_heard = now;
                    if f.kind == Kind::Shutdown {
                        return 0;
                    }
                    receive(f, &mut held, &jobs, &mut log);
                }
                if let Some(value) = finished {
                    broken |= conn.queue(frame(Kind::Result, held, value)).is_err();
                }
                if now >= next_beat {
                    next_beat = (next_beat + HEARTBEAT_NS).max(now + HEARTBEAT_NS / 2);
                    broken |= conn.queue(frame(Kind::Heartbeat, held, 0)).is_err();
                }
                broken |= conn.flush().is_err();
                if broken || now - last_heard > LINK_TIMEOUT_NS {
                    log.emit(Code::LINK_DOWN, &[("node", id as u64), ("silent_us", (now - last_heard) / 1000)]);
                    Link::Down { retry_at: now + backoff.next_delay() }
                } else {
                    Link::Up { conn, last_heard }
                }
            }
        };
    }
}

fn receive(f: Frame, held: &mut Option<Held>, jobs: &std::sync::mpsc::SyncSender<Frame>, log: &mut Log) {
    match f.kind {
        Kind::Assign => {
            if held.is_some() || jobs.try_send(f).is_err() {
                log.emit(Code::ASSIGN_DROPPED, &[("node", f.node as u64), ("token", f.token)]);
            } else {
                *held = Some(Held { task: f.task, token: f.token, value: None });
            }
        }
        Kind::Ack | Kind::Reject if held.is_some_and(|h| h.token == f.token) => *held = None,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_a_cap_and_resets() {
        let mut b = Backoff::new(1);
        let within = |d: u64, base: u64| d >= base * 3 / 4 && d <= base * 5 / 4;
        for base in [20, 40, 80, 160, 320, 500, 500] {
            assert!(within(b.next_delay(), base * MS));
        }
        b.reset();
        assert!(within(b.next_delay(), 20 * MS));
    }
}
