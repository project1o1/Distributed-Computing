use crate::checkpoint::Store;
use crate::clock::{now_ns, sleep_ns, splitmix};
use crate::config::*;
use crate::events::{Code, Event};
use crate::lease::Lease;
use crate::worker::compute;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const WORKERS: u32 = 4;
const TARGET: u32 = 1;
const RUN_TIMEOUT_NS: u64 = 20_000 * MS;
const OUTAGE_NS: u64 = 700 * MS;

pub struct Config {
    pub runs: usize,
    pub calibration_runs: usize,
    /// Runs in flight at once. Calibration uses the same number, so the grace period reflects the same load.
    pub jobs: usize,
    pub tasks: usize,
    pub work_ms: u64,
    pub out: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    WorkerKill,
    WorkerBriefStop,
    WorkerLongStop,
    NetworkSilence,
    CoordinatorKill,
    CoordinatorHang,
    CorruptCheckpoint,
}

impl Fault {
    pub const ALL: [Fault; 8] = [
        Fault::None,
        Fault::WorkerKill,
        Fault::WorkerBriefStop,
        Fault::WorkerLongStop,
        Fault::NetworkSilence,
        Fault::CoordinatorKill,
        Fault::CoordinatorHang,
        Fault::CorruptCheckpoint,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Fault::None => "no fault",
            Fault::WorkerKill => "worker kill -9",
            Fault::WorkerBriefStop => "worker SIGSTOP, brief",
            Fault::WorkerLongStop => "worker SIGSTOP, long",
            Fault::NetworkSilence => "network silence",
            Fault::CoordinatorKill => "coordinator kill -9",
            Fault::CoordinatorHang => "coordinator SIGSTOP",
            Fault::CorruptCheckpoint => "corrupt checkpoint",
        }
    }

    fn hits_coordinator(self) -> bool {
        matches!(self, Fault::CoordinatorKill | Fault::CoordinatorHang | Fault::CorruptCheckpoint)
    }
}

#[derive(Debug, Default)]
struct Outcome {
    completed: bool,
    detect: Option<u64>,
    recover: Option<u64>,
    duplicates: u64,
    lost: u64,
    wrong: u64,
    stale: u64,
    redelivered: u64,
    recomputed: u64,
    restarts: u64,
    grants: u64,
    fence_violations: u64,
    wall: u64,
    notes: Vec<&'static str>,
}

/// Kills its process on drop, so a failed run leaves nothing behind.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn signal(pid: u32, sig: i32) {
    unsafe { libc::kill(pid as i32, sig) };
}

struct Tail {
    path: PathBuf,
    offset: u64,
    partial: String,
    events: Vec<Event>,
}

impl Tail {
    fn new(path: PathBuf) -> Self {
        Tail { path, offset: 0, partial: String::new(), events: Vec::new() }
    }

    fn poll(&mut self) {
        let Ok(mut f) = File::open(&self.path) else { return };
        let _ = f.seek(SeekFrom::Start(self.offset));
        self.offset += f.read_to_string(&mut self.partial).unwrap_or(0) as u64;
        while let Some(end) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=end).collect();
            self.events.extend(Event::parse(&line));
        }
    }

    fn wait<T>(&mut self, deadline: u64, mut find: impl FnMut(&[Event]) -> Option<T>) -> Option<T> {
        loop {
            self.poll();
            if let Some(found) = find(&self.events) {
                return Some(found);
            }
            if now_ns() > deadline {
                return None;
            }
            sleep_ns(MS);
        }
    }

    fn count(&self, code: Code) -> u64 {
        self.events.iter().filter(|e| e.code == code).count() as u64
    }
}

/// Picks a listening port below the ephemeral range, where no outgoing connection can take it during a restart.
fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    loop {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed) as u32 + std::process::id();
        let port = 20_000 + (offset % 10_000) as u16;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

const PASS: u8 = 0;
const HOLD: u8 = 1;
const STOP: u8 = 2;

/// A TCP relay in front of one worker. While held it forwards nothing and keeps every socket open, like a partition.
struct Relay {
    port: u16,
    mode: Arc<AtomicU8>,
}

impl Relay {
    fn start(upstream: u16) -> io::Result<Relay> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let mode = Arc::new(AtomicU8::new(PASS));
        let shared = mode.clone();
        std::thread::spawn(move || {
            let mut pairs: Vec<(TcpStream, TcpStream)> = Vec::new();
            loop {
                match shared.load(Ordering::Relaxed) {
                    STOP => return,
                    HOLD => {}
                    _ => {
                        while let Ok((down, _)) = listener.accept() {
                            if let Ok(up) = TcpStream::connect(("127.0.0.1", upstream)) {
                                let _ = (down.set_nonblocking(true), up.set_nonblocking(true));
                                let _ = (down.set_nodelay(true), up.set_nodelay(true));
                                pairs.push((down, up));
                            }
                        }
                        pairs.retain(|(down, up)| forward(down, up) && forward(up, down));
                    }
                }
                sleep_ns(MS);
            }
        });
        Ok(Relay { port, mode })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.mode.store(STOP, Ordering::Relaxed);
    }
}

fn forward(mut from: &TcpStream, mut to: &TcpStream) -> bool {
    let mut buf = [0u8; 2048];
    match from.read(&mut buf) {
        Ok(0) => false,
        Ok(n) => to.write_all(&buf[..n]).is_ok(),
        Err(e) => e.kind() == io::ErrorKind::WouldBlock,
    }
}

struct Plant {
    tail: Tail,
    supervisor: Proc,
    workers: Vec<Proc>,
    relay: Option<Relay>,
    dir: PathBuf,
}

impl Drop for Plant {
    fn drop(&mut self) {
        let _ = self.supervisor.0.kill();
        self.tail.poll();
        let last = self.tail.events.iter().rfind(|e| {
            matches!(e.code, Code::SUP_SPAWN | Code::SUP_STOPPED | Code::COORD_CRASH | Code::COORD_HANG)
        });
        if let Some(pid) = last.filter(|e| e.code == Code::SUP_SPAWN).and_then(|e| e.get("pid")) {
            signal(pid as u32, libc::SIGKILL);
        }
    }
}

impl Plant {
    fn start(cfg: &Config, dir: &Path, fault: Fault, grace_ms: u64) -> io::Result<Plant> {
        fs::create_dir_all(dir)?;
        let exe = std::env::current_exe()?;
        let port = free_port();
        let run = |args: &[String]| {
            Command::new(&exe).args(args).arg("--dir").arg(dir).stdin(Stdio::null()).spawn().map(Proc)
        };
        let args = |text: String| text.split(' ').map(String::from).collect::<Vec<_>>();
        let relay = (fault == Fault::NetworkSilence).then(|| Relay::start(port)).transpose()?;
        let supervisor = run(&args(format!(
            "supervisor --port {port} --tasks {} --work-ms {} --grace-ms {grace_ms}",
            cfg.tasks, cfg.work_ms
        )))?;
        let mut workers = Vec::new();
        for id in 1..=WORKERS {
            let port = relay.as_ref().filter(|_| id == TARGET).map_or(port, |r| r.port);
            workers.push(run(&args(format!("worker --id {id} --port {port}")))?);
        }
        let tail = Tail::new(dir.join("events.jsonl"));
        Ok(Plant { tail, supervisor, workers, relay, dir: dir.to_path_buf() })
    }

    fn target_pid(&self) -> u32 {
        self.workers[TARGET as usize - 1].0.id()
    }

    fn coordinator_pid(&self) -> Option<u32> {
        let spawn = self.tail.events.iter().rfind(|e| e.code == Code::SUP_SPAWN)?;
        spawn.get("pid").map(|p| p as u32)
    }
}

fn run_once(cfg: &Config, dir: &Path, fault: Fault, seed: u64, grace_ms: u64) -> io::Result<Outcome> {
    let started = now_ns();
    let deadline = started + RUN_TIMEOUT_NS;
    let mut rng = seed;
    let mut plant = Plant::start(cfg, dir, fault, grace_ms)?;
    let mut injected = None;

    if fault != Fault::None {
        let after = cfg.tasks as u64 * (10 + splitmix(&mut rng) % 21) / 100;
        let seen = plant.tail.wait(deadline, |ev| {
            let done = ev.iter().filter(|e| e.code == Code::RESULT_ACCEPTED).count() as u64;
            (done >= after).then_some(ev.len())
        });
        if let Some(seen) = seen {
            if !fault.hits_coordinator() {
                plant.tail.wait(deadline, |ev| {
                    let fresh = ev[seen..].iter();
                    fresh.filter(|e| e.code == Code::LEASE_GRANT).find(|e| e.get("node") == Some(TARGET as u64)).map(|_| ())
                });
            }
            sleep_ns(splitmix(&mut rng) % (cfg.work_ms * MS / 2));
            injected = Some(inject(&mut plant, fault, grace_ms, seed)?);
        }
    }

    let mut out = Outcome::default();
    while now_ns() < deadline {
        if let Some(status) = plant.supervisor.0.try_wait()? {
            out.completed = status.success();
            break;
        }
        sleep_ns(2 * MS);
    }
    out.wall = now_ns() - started;
    plant.tail.poll();
    audit(cfg, &plant, &mut out)?;
    if let Some(times) = injected {
        measure(fault, &plant.tail.events, times, &mut out);
    }
    behaved(fault, &plant.tail, &mut out);
    if out.completed && !workers_exited(&mut plant, fault)? {
        out.notes.push("worker did not exit after the job finished");
    }
    Ok(out)
}

fn workers_exited(plant: &mut Plant, fault: Fault) -> io::Result<bool> {
    let deadline = now_ns() + 1000 * MS;
    let killed = (fault == Fault::WorkerKill).then_some(TARGET as usize - 1);
    for (i, worker) in plant.workers.iter_mut().enumerate() {
        while Some(i) != killed {
            match worker.0.try_wait()? {
                Some(status) if status.success() => break,
                None if now_ns() < deadline => sleep_ns(2 * MS),
                _ => return Ok(false),
            }
        }
    }
    Ok(true)
}

/// When the fault started and when it was lifted.
#[derive(Clone, Copy)]
struct Injected {
    start: u64,
    lifted: u64,
}

fn inject(plant: &mut Plant, fault: Fault, grace_ms: u64, seed: u64) -> io::Result<Injected> {
    let hold = |ns: u64| sleep_ns(ns);
    let worker = plant.target_pid();
    plant.tail.poll();
    let coordinator = plant.coordinator_pid().expect("the supervisor logged a spawn");
    let mut start = now_ns();
    match fault {
        Fault::None => {}
        Fault::WorkerKill => signal(worker, libc::SIGKILL),
        Fault::WorkerBriefStop | Fault::WorkerLongStop => {
            signal(worker, libc::SIGSTOP);
            hold(match fault {
                Fault::WorkerBriefStop => K_MISSES * HEARTBEAT_NS + grace_ms * MS / 4,
                _ => OUTAGE_NS,
            });
            signal(worker, libc::SIGCONT);
        }
        Fault::NetworkSilence => {
            let relay = plant.relay.as_ref().expect("this fault runs with a relay");
            relay.mode.store(HOLD, Ordering::Relaxed);
            hold(OUTAGE_NS);
            relay.mode.store(PASS, Ordering::Relaxed);
        }
        Fault::CoordinatorKill => signal(coordinator, libc::SIGKILL),
        Fault::CoordinatorHang => signal(coordinator, libc::SIGSTOP),
        Fault::CorruptCheckpoint => {
            // Frozen first, so the slot that gets damaged is still the newest one when the process dies.
            signal(coordinator, libc::SIGSTOP);
            corrupt_newest(&Store::new(&plant.dir), seed)?;
            start = now_ns();
            signal(coordinator, libc::SIGKILL);
        }
    }
    Ok(Injected { start, lifted: now_ns() })
}

fn corrupt_newest(store: &Store, seed: u64) -> io::Result<()> {
    let (seq, _) = store.newest()?.expect("a running coordinator has a valid checkpoint");
    let path = store.path(seq);
    let mut bytes = fs::read(&path)?;
    match seed % 3 {
        0 => {
            let bit = splitmix(&mut { seed }) as usize % (bytes.len() * 8);
            bytes[bit / 8] ^= 1 << (bit % 8);
        }
        1 => bytes.truncate(bytes.len() / 2),
        _ => bytes.fill(0),
    }
    fs::write(&path, bytes)
}

/// Checks the final checkpoint on disk against independently computed values.
fn audit(cfg: &Config, plant: &Plant, out: &mut Outcome) -> io::Result<()> {
    let Some((_, table)) = Store::new(&plant.dir).newest()? else {
        out.lost = cfg.tasks as u64;
        return Ok(());
    };
    let mut expected_sum = 0u64;
    for id in 0..cfg.tasks {
        let value = compute(id as u32);
        expected_sum = expected_sum.wrapping_add(value);
        match table.tasks.get(id) {
            Some(t) => {
                out.duplicates += t.applied.saturating_sub(1) as u64;
                out.lost += (t.applied == 0) as u64;
                let stored = matches!(t.lease, Lease::Done { value: v, .. } if v == value);
                out.wrong += (t.applied > 0 && !stored) as u64;
            }
            None => out.lost += 1,
        }
    }
    if table.sum != expected_sum {
        out.notes.push("sum mismatch");
    }
    let tail = &plant.tail;
    out.stale = tail.count(Code::RESULT_STALE);
    out.redelivered = tail.count(Code::RESULT_DUPLICATE);
    out.recomputed = tail.count(Code::RESULT_ACCEPTED).saturating_sub(cfg.tasks as u64);
    out.restarts = tail.count(Code::SUP_SPAWN).saturating_sub(1);
    (out.grants, out.fence_violations) = replay(&tail.events);
    Ok(())
}

/// Replays the event log. Every token must exceed all earlier ones, and every accepted result must match the lease
/// that was open for its task. This catches a stale result that was accepted once, which the final totals cannot show.
fn replay(events: &[Event]) -> (u64, u64) {
    let mut open: HashMap<u64, u64> = HashMap::new();
    let mut accepted: HashSet<u64> = HashSet::new();
    let (mut newest, mut grants, mut violations) = (0, 0, 0);
    for e in events {
        let (task, token) = (e.get("task").unwrap_or(u64::MAX), e.get("token").unwrap_or(0));
        match e.code {
            Code::COORD_RECOVERING => open.clear(),
            Code::LEASE_GRANT => {
                grants += 1;
                violations += (token <= newest) as u64;
                newest = newest.max(token);
                open.insert(task, token);
            }
            Code::LEASE_REVOKED | Code::LEASE_EXPIRED => {
                open.remove(&task);
            }
            Code::RESULT_ACCEPTED => {
                violations += (open.remove(&task) != Some(token)) as u64;
                violations += !accepted.insert(token) as u64;
            }
            _ => {}
        }
    }
    (grants, violations)
}

fn measure(fault: Fault, events: &[Event], at: Injected, out: &mut Outcome) {
    let target = Some(TARGET as u64);
    let first = |from: u64, code: Code, node: Option<u64>| {
        let mut hits = events.iter().filter(|e| e.t >= from && e.code == code);
        hits.find(|e| node.is_none() || e.get("node") == node).map(|e| e.t)
    };
    let detected = match fault {
        Fault::None => None,
        Fault::CoordinatorKill => first(at.start, Code::COORD_CRASH, None),
        Fault::CoordinatorHang => first(at.start, Code::COORD_HANG, None),
        Fault::CorruptCheckpoint => first(at.start, Code::CKPT_SLOT_INVALID, None),
        _ => first(at.start, Code::NODE_SUSPECT, target),
    };
    out.detect = detected.map(|t| t - at.start);
    out.recover = match fault {
        Fault::None => None,
        Fault::WorkerBriefStop => first(at.lifted, Code::NODE_ALIVE, target).map(|t| t - at.lifted),
        _ if fault.hits_coordinator() => {
            detected.and_then(|d| first(d, Code::LEASE_GRANT, None)).map(|t| t - at.start)
        }
        _ => {
            let revoked = events.iter().find(|e| {
                e.t >= at.start && e.code == Code::LEASE_REVOKED && e.get("node") == target
            });
            revoked.and_then(|r| {
                let mut later = events.iter().filter(|e| e.t >= r.t && e.code == Code::LEASE_GRANT);
                later.find(|e| e.get("task") == r.get("task")).map(|e| e.t - at.start)
            })
        }
    };
}

/// Notes every way a run departed from the design.
fn behaved(fault: Fault, tail: &Tail, out: &mut Outcome) {
    let target = |code: Code| {
        tail.events.iter().filter(|e| e.code == code && e.get("node") == Some(TARGET as u64)).count()
    };
    let bystander = |code: Code| {
        tail.events.iter().any(|e| e.code == code && e.get("node") != Some(TARGET as u64))
    };
    let measured = fault == Fault::None || (out.detect.is_some() && out.recover.is_some());
    let fenced = out.fence_violations == 0;
    let mut expect = |ok: bool, note: &'static str| {
        if !ok {
            out.notes.push(note);
        }
    };
    let restarts = tail.count(Code::SUP_SPAWN).saturating_sub(1);
    expect(restarts == fault.hits_coordinator() as u64, "unexpected restart count");
    expect(measured, "detection or recovery not measured");
    expect(fenced, "fencing violation");
    expect(tail.count(Code::LEASE_EXPIRED) == 0, "lease expired");
    expect(tail.count(Code::COORD_STALL) == 0, "coordinator tick stalled over 50 ms");
    expect(tail.count(Code::FRAME_INVALID) == 0, "invalid frame");
    if !fault.hits_coordinator() {
        expect(!bystander(Code::NODE_SUSPECT), "healthy worker suspected");
    }
    match fault {
        Fault::None => expect(target(Code::NODE_SUSPECT) == 0, "healthy worker suspected"),
        Fault::WorkerKill => expect(target(Code::NODE_DEAD) == 1, "worker not declared dead once"),
        Fault::WorkerBriefStop => {
            expect(target(Code::NODE_SUSPECT) >= 1, "worker never suspected");
            expect(target(Code::NODE_DEAD) == 0, "slow worker declared dead");
        }
        Fault::WorkerLongStop | Fault::NetworkSilence => {
            expect(target(Code::NODE_DEAD) == 1, "worker not declared dead once");
            let rejoined = tail.events.iter().skip_while(|e| e.code != Code::NODE_DEAD);
            let rejoined = rejoined.filter(|e| e.code == Code::NODE_ALIVE).any(|e| e.get("node") == Some(TARGET as u64));
            expect(rejoined, "worker did not rejoin");
        }
        Fault::CoordinatorKill => expect(tail.count(Code::COORD_CRASH) == 1, "crash not logged once"),
        Fault::CoordinatorHang => expect(tail.count(Code::COORD_HANG) == 1, "hang not logged once"),
        Fault::CorruptCheckpoint => {
            expect(tail.count(Code::CKPT_SLOT_INVALID) == 1, "bad slot not logged once")
        }
    }
}

/// Nearest-rank percentile of a sorted slice.
fn percentile(sorted: &[u64], p: usize) -> u64 {
    sorted[(sorted.len() * p).div_ceil(100).max(1) - 1]
}

fn spread_ms(mut ns: Vec<u64>) -> String {
    if ns.is_empty() {
        return "n/a".into();
    }
    ns.sort_unstable();
    let ms = |v: u64| v as f64 / MS as f64;
    format!("{:.1} / {:.1} / {:.1}", ms(percentile(&ns, 50)), ms(percentile(&ns, 95)), ms(ns[ns.len() - 1]))
}

struct Trial {
    fault: Fault,
    run: usize,
    seed: u64,
    grace_ms: u64,
    dir: PathBuf,
}

/// Runs every trial with `cfg.jobs` in flight and returns the outcomes in trial order.
fn run_all(cfg: &Config, trials: &[Trial]) -> io::Result<Vec<Outcome>> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..cfg.jobs {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(t) = trials.get(i) else { return };
                let out = run_once(cfg, &t.dir, t.fault, t.seed, t.grace_ms);
                results.lock().unwrap().push((i, out));
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, out)| out).collect()
}

fn calibrate(cfg: &Config, scratch: &Path) -> io::Result<(String, u64)> {
    let trials: Vec<Trial> = (0..cfg.calibration_runs)
        .map(|run| Trial {
            fault: Fault::None,
            run,
            seed: run as u64,
            grace_ms: 1000,
            dir: scratch.join(format!("calibrate-{run}")),
        })
        .collect();
    let mut jitter = Vec::new();
    for (trial, out) in trials.iter().zip(run_all(cfg, &trials)?) {
        if !out.completed {
            return Err(io::Error::other(format!("calibration did not finish: {}", trial.dir.display())));
        }
        let text = fs::read_to_string(trial.dir.join("jitter_us.txt"))?;
        jitter.extend(text.lines().filter_map(|l| l.parse::<u64>().ok()));
        fs::remove_dir_all(&trial.dir)?;
    }
    jitter.sort_unstable();
    let max_us = *jitter.last().ok_or_else(|| io::Error::other("no jitter samples"))?;
    let grace_ms = grace_ns(max_us * 1000) / MS;
    let text = format!(
        "Heartbeat jitter over {} samples: p50 {:.2} ms, p99 {:.2} ms, max {:.2} ms. Grace period: {} ms.",
        jitter.len(),
        percentile(&jitter, 50) as f64 / 1000.0,
        percentile(&jitter, 99) as f64 / 1000.0,
        max_us as f64 / 1000.0,
        grace_ms
    );
    Ok((text, grace_ms))
}

fn summary_row(fault: Fault, outcomes: &[&Outcome]) -> String {
    let runs = outcomes.len();
    let total = |get: fn(&Outcome) -> u64| outcomes.iter().map(|o| get(o)).sum::<u64>();
    let completed = outcomes.iter().filter(|o| o.completed).count();
    let designed = outcomes.iter().filter(|o| o.completed && o.notes.is_empty()).count();
    format!(
        "| {} | {runs} | {} | {} | {} | {} | {} | {} | {completed}/{runs} | {designed}/{runs} |\n",
        fault.name(),
        spread_ms(outcomes.iter().filter_map(|o| o.detect).collect()),
        spread_ms(outcomes.iter().filter_map(|o| o.recover).collect()),
        total(|o| o.duplicates),
        total(|o| o.lost),
        total(|o| o.wrong),
        total(|o| o.stale),
    )
}

pub fn run(cfg: Config) -> io::Result<i32> {
    fs::create_dir_all(&cfg.out)?;
    let scratch = PathBuf::from("runs").join(format!("campaign-{}", std::process::id()));
    let (calibration, grace_ms) = calibrate(&cfg, &scratch)?;
    println!("{calibration}");

    // Faults are interleaved, so a slow spell on the host does not land on a single fault.
    let mut trials = Vec::new();
    for run in 0..cfg.runs {
        for (f, fault) in Fault::ALL.into_iter().enumerate() {
            let dir = scratch.join(format!("{f}-{run}"));
            trials.push(Trial { fault, run, seed: (f * 1000 + run) as u64, grace_ms, dir });
        }
    }
    let outcomes = run_all(&cfg, &trials)?;

    let mut csv = File::create(cfg.out.join("campaign.csv"))?;
    writeln!(csv, "fault,run,completed,detect_ms,recover_ms,duplicates,lost,wrong,stale_rejected,redelivered,recomputed,restarts,grants,fence_violations,wall_ms,notes")?;
    for (trial, out) in trials.iter().zip(&outcomes) {
        let ms = |v: Option<u64>| v.map_or(String::new(), |v| format!("{:.3}", v as f64 / MS as f64));
        writeln!(
            csv,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            trial.fault.name().replace(',', ""),
            trial.run,
            out.completed,
            ms(out.detect),
            ms(out.recover),
            out.duplicates,
            out.lost,
            out.wrong,
            out.stale,
            out.redelivered,
            out.recomputed,
            out.restarts,
            out.grants,
            out.fence_violations,
            out.wall / MS,
            out.notes.join("; ")
        )?;
        if out.completed && out.notes.is_empty() {
            fs::remove_dir_all(&trial.dir)?;
        } else {
            println!("{} run {}: {out:?} (kept {})", trial.fault.name(), trial.run, trial.dir.display());
        }
    }

    let mut summary = format!(
        "{calibration}\n\n| fault | runs | detection p50 / p95 / max (ms) | recovery p50 / p95 / max (ms) | duplicates | lost | wrong values | stale results rejected | completed | as designed |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n"
    );
    for fault in Fault::ALL {
        let of_fault = trials.iter().zip(&outcomes).filter(|(t, _)| t.fault == fault);
        summary.push_str(&summary_row(fault, &of_fault.map(|(_, o)| o).collect::<Vec<_>>()));
    }
    let total = |get: fn(&Outcome) -> u64| outcomes.iter().map(get).sum::<u64>();
    summary.push_str(&format!(
        "\nLog replay over all runs: {} leases granted, {} fencing violations.\n",
        total(|o| o.grants),
        total(|o| o.fence_violations)
    ));
    println!("{summary}");
    fs::write(cfg.out.join("summary.md"), summary)?;
    let _ = fs::remove_dir(&scratch);
    let clean = outcomes.iter().all(|o| o.completed && o.notes.is_empty() && o.duplicates + o.lost + o.wrong == 0);
    Ok(if clean { 0 } else { 1 })
}
