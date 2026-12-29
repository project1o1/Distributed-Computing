use crate::checkpoint::{newest, Slot, Store};
use crate::clock::{now_ns, sleep_ns, Ticker};
use crate::config::*;
use crate::events::{Code, Log};
use crate::lease::{LeaseEvent, Refused, Table};
use crate::node::{Node, NodeEvent, NodeState};
use crate::wire::{Conn, Frame, Kind, LinkError};
use std::collections::BTreeMap;
use std::io::Write;
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};

pub const EXIT_FAULT: i32 = 1;
pub const EXIT_NO_CHECKPOINT: i32 = 4;

pub struct Config {
    pub port: u16,
    pub dir: PathBuf,
    pub tasks: usize,
    pub work_ms: u64,
    pub grace_ns: u64,
    /// Set on every restart. A missing checkpoint is then a fault and not a first boot.
    pub resume: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoordState {
    Recovering,
    /// No live worker.
    Waiting,
    Running,
    /// Every task is done and the last checkpoint is not on disk yet.
    Draining,
    Complete,
}

#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub live_workers: bool,
    pub all_done: bool,
    pub durable: bool,
}

impl CoordState {
    pub fn step(self, f: Facts) -> CoordState {
        use CoordState::*;
        match self {
            Complete => Complete,
            _ if f.all_done && f.durable => Complete,
            _ if f.all_done => Draining,
            _ if f.live_workers => Running,
            _ => Waiting,
        }
    }

    fn code(self) -> Code {
        match self {
            CoordState::Recovering => Code::COORD_RECOVERING,
            CoordState::Waiting => Code::COORD_WAITING,
            CoordState::Running => Code::COORD_RUNNING,
            CoordState::Draining => Code::COORD_DRAINING,
            CoordState::Complete => Code::COORD_COMPLETE,
        }
    }
}

struct Peer {
    node: Node,
    conn: Option<Conn>,
    /// Result counted in memory whose checkpoint is still being written: (task, token, table version).
    awaiting_ack: Option<(u32, u64, u64)>,
    /// A token from an ended lease that the worker is still computing. It gets no new work until that clears.
    busy_with: u64,
    last_beat: Option<u64>,
}

struct Writer {
    jobs: SyncSender<(u64, Table)>,
    done: Receiver<std::io::Result<u64>>,
    in_flight_since: Option<u64>,
    durable: u64,
    next_seq: u64,
    next_due: u64,
}

impl Writer {
    /// The disk flush runs on its own thread so that a slow disk cannot delay a heartbeat deadline.
    fn start(store: Store, next_seq: u64) -> Self {
        let (jobs, inbox) = sync_channel::<(u64, Table)>(1);
        let (outbox, done) = sync_channel(1);
        std::thread::spawn(move || {
            for (seq, table) in inbox {
                if outbox.send(store.write(seq, &table).map(|_| table.version)).is_err() {
                    break;
                }
            }
        });
        Writer { jobs, done, in_flight_since: None, durable: 0, next_seq, next_due: 0 }
    }

    fn step(&mut self, now: u64, table: &Table) -> Result<(), ()> {
        match self.done.try_recv() {
            Ok(Ok(version)) => {
                self.durable = version;
                self.in_flight_since = None;
            }
            Ok(Err(_)) | Err(TryRecvError::Disconnected) => return Err(()),
            Err(TryRecvError::Empty) => {
                if self.in_flight_since.is_some_and(|t| now - t > CHECKPOINT_STALL_NS) {
                    return Err(());
                }
            }
        }
        if self.in_flight_since.is_none() && table.version > self.durable && now >= self.next_due {
            self.jobs.try_send((self.next_seq, table.clone())).map_err(|_| ())?;
            self.next_seq += 1;
            self.next_due = now + CHECKPOINT_NS;
            self.in_flight_since = Some(now);
        }
        Ok(())
    }
}

struct Coordinator {
    cfg: Config,
    log: Log,
    table: Table,
    peers: BTreeMap<u32, Peer>,
    /// Accepted sockets that have not sent a hello yet, with their accept time.
    anonymous: Vec<(Conn, u64)>,
    writer: Writer,
    state: CoordState,
    jitter_us: Vec<u64>,
}

pub fn run(cfg: Config) -> i32 {
    let mut log = match Log::open(&cfg.dir.join("events.jsonl"), "coord") {
        Ok(log) => log,
        Err(_) => return EXIT_FAULT,
    };
    // The port is the lock on this directory: nothing touches the checkpoints before it is held.
    let Some(listener) = bind(cfg.port) else {
        log.emit(Code::COORD_BIND, &[("port", cfg.port as u64)]);
        return EXIT_FAULT;
    };
    let store = Store::new(&cfg.dir);
    let (table, next_seq) = match recover(&cfg, &store, &mut log) {
        Ok(r) => r,
        Err(code) => return code,
    };
    log.epoch = table.epoch;
    log.emit(Code::COORD_RECOVERING, &[]);
    Coordinator {
        cfg,
        log,
        table,
        peers: BTreeMap::new(),
        anonymous: Vec::new(),
        writer: Writer::start(store, next_seq),
        state: CoordState::Recovering,
        jitter_us: Vec::new(),
    }
    .serve(listener)
}

fn bind(port: u16) -> Option<TcpListener> {
    let give_up = now_ns() + BIND_RETRY_NS;
    loop {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => return l.set_nonblocking(true).is_ok().then_some(l),
            Err(_) if now_ns() < give_up => sleep_ns(10 * MS),
            Err(_) => return None,
        }
    }
}

/// Loads the newest valid slot, starts a new epoch and writes it to both slots before any token is issued.
/// Losing either slot afterwards therefore cannot bring an old epoch back.
fn recover(cfg: &Config, store: &Store, log: &mut Log) -> Result<(Table, u64), i32> {
    let io_fault = |log: &mut Log| {
        log.emit(Code::CKPT_IO, &[]);
        EXIT_FAULT
    };
    let slots = store.read().map_err(|_| io_fault(log))?;
    let first_boot = !cfg.resume && slots.iter().all(|s| matches!(s, Slot::Missing));
    for (i, slot) in slots.iter().enumerate() {
        if !first_boot && !matches!(slot, Slot::Valid(..)) {
            log.emit(Code::CKPT_SLOT_INVALID, &[("slot", i as u64)]);
        }
    }
    let (seq, mut table) = match newest(slots) {
        Some(found) => found,
        None if first_boot => (0, Table::new(cfg.tasks)),
        None => {
            log.emit(Code::CKPT_NONE_VALID, &[]);
            return Err(EXIT_NO_CHECKPOINT);
        }
    };
    table.epoch += 1;
    for next in [seq + 1, seq + 2] {
        store.write(next, &table).map_err(|_| io_fault(log))?;
    }
    Ok((table, seq + 3))
}

impl Coordinator {
    fn serve(mut self, listener: TcpListener) -> i32 {
        let mut ticker = Ticker::new(TICK_NS);
        let mut next_beat = 0;
        let mut supervised = set_nonblocking(&std::io::stdout());
        loop {
            let tick = ticker.wait();
            let now = tick.now;
            if tick.gap > HEARTBEAT_NS {
                self.log.emit(Code::COORD_STALL, &[("gap_us", tick.gap / 1000)]);
                for p in self.peers.values_mut() {
                    p.node.excuse(tick.gap, now);
                }
            }
            // Input is drained before any deadline is judged, so a late tick cannot turn into a false timeout.
            self.accept(&listener, now);
            self.receive(now);
            self.judge(now);
            if self.writer.step(now, &self.table).is_err() {
                self.log.emit(Code::CKPT_IO, &[]);
                return EXIT_FAULT;
            }
            self.acknowledge();
            self.assign(now);
            self.advance();
            self.flush(now);
            if supervised && now >= next_beat {
                next_beat = now + BEAT_NS;
                match std::io::stdout().write_all(b".").and_then(|_| std::io::stdout().flush()) {
                    Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => {
                        supervised = false;
                        self.log.emit(Code::SUP_LOST, &[]);
                    }
                    _ => {}
                }
            }
            if self.state == CoordState::Complete {
                return self.finish(&mut ticker);
            }
        }
    }

    fn accept(&mut self, listener: &TcpListener, now: u64) {
        while let Ok((stream, _)) = listener.accept() {
            let open = self.anonymous.len() + self.peers.values().filter(|p| p.conn.is_some()).count();
            match Conn::new(stream) {
                Ok(conn) if open < MAX_CONNS => self.anonymous.push((conn, now)),
                _ => self.log.emit(Code::CONN_REFUSED, &[("open", open as u64)]),
            }
        }
    }

    fn receive(&mut self, now: u64) {
        for (mut conn, since) in std::mem::take(&mut self.anonymous) {
            let (frames, error) = conn.poll();
            match frames.first() {
                Some(f) if f.kind == Kind::Hello && error.is_none() => {
                    let node = f.node;
                    if self.hello(*f, conn, now) {
                        for f in &frames[1..] {
                            self.handle(node, *f, now);
                        }
                    }
                }
                None if error.is_none() && now - since < LINK_TIMEOUT_NS => self.anonymous.push((conn, since)),
                None => {}
                Some(_) => self.log.emit(Code::FRAME_INVALID, &[]),
            }
        }
        let ids: Vec<u32> = self.peers.keys().copied().collect();
        for id in ids {
            let Some(conn) = self.peers.get_mut(&id).and_then(|p| p.conn.as_mut()) else { continue };
            let (frames, error) = conn.poll();
            for f in frames {
                self.handle(id, f, now);
            }
            if let Some(e) = error {
                if matches!(e, LinkError::BadFrame) {
                    self.log.emit(Code::FRAME_INVALID, &[("node", id as u64)]);
                }
                self.drop_conn(id, now);
            }
        }
    }

    fn hello(&mut self, f: Frame, conn: Conn, now: u64) -> bool {
        let id = f.node;
        if !self.peers.contains_key(&id) && self.peers.len() == MAX_CONNS {
            self.log.emit(Code::CONN_REFUSED, &[("node", id as u64)]);
            return false;
        }
        let grace = self.cfg.grace_ns;
        let peer = self.peers.entry(id).or_insert_with(|| Peer {
            node: Node::new(f.value, now, grace),
            conn: None,
            awaiting_ack: None,
            busy_with: 0,
            last_beat: None,
        });
        peer.node.step(NodeEvent::Hello, now);
        let restarted = peer.node.incarnation != f.value;
        peer.node.incarnation = f.value;
        peer.conn = Some(conn);
        peer.awaiting_ack = None;
        peer.last_beat = None;
        let keeps_lease = !restarted && self.table.held_by(id).is_some_and(|(_, token)| token == f.token);
        self.peers.get_mut(&id).unwrap().busy_with = if keeps_lease { 0 } else { f.token };
        if !keeps_lease {
            self.revoke(id);
        }
        self.log.emit(Code::NODE_ALIVE, &[("node", id as u64), ("hello", 1)]);
        self.send(id, Kind::Welcome, 0, 0, 0);
        true
    }

    fn handle(&mut self, id: u32, f: Frame, now: u64) {
        let Some(peer) = self.peers.get_mut(&id) else { return };
        if let Some(NodeState::Alive) = peer.node.step(NodeEvent::Frame, now) {
            self.log.emit(Code::NODE_ALIVE, &[("node", id as u64), ("hello", 0)]);
        }
        match f.kind {
            Kind::Heartbeat => {
                if f.token == 0 {
                    peer.busy_with = 0;
                }
                if let Some(last) = peer.last_beat.replace(now) {
                    if self.jitter_us.len() < 4096 {
                        self.jitter_us.push((now - last).saturating_sub(HEARTBEAT_NS) / 1000);
                    }
                }
                self.send(id, Kind::HeartbeatEcho, 0, 0, 0);
            }
            Kind::Result => self.result(id, f),
            _ => self.log.emit(Code::FRAME_INVALID, &[("node", id as u64)]),
        }
    }

    fn result(&mut self, id: u32, f: Frame) {
        let fields = [("node", id as u64), ("task", f.task as u64), ("token", f.token)];
        let outcome = self.table.complete(f.task, f.token, f.value);
        let peer = self.peers.get_mut(&id).unwrap();
        if peer.busy_with == f.token {
            peer.busy_with = 0;
        }
        match outcome {
            Ok(()) => {
                peer.awaiting_ack = Some((f.task, f.token, self.table.version));
                self.log.emit(Code::RESULT_ACCEPTED, &fields);
            }
            Err(Refused::Duplicate) => {
                let version = self.table.tasks[f.task as usize].done_version;
                peer.awaiting_ack = Some((f.task, f.token, version));
                self.log.emit(Code::RESULT_DUPLICATE, &fields);
            }
            Err(_) => {
                self.log.emit(Code::RESULT_STALE, &fields);
                self.send(id, Kind::Reject, f.task, f.token, 0);
            }
        }
    }

    fn judge(&mut self, now: u64) {
        let ids: Vec<u32> = self.peers.keys().copied().collect();
        for id in ids {
            match self.peers.get_mut(&id).unwrap().node.step(NodeEvent::Tick, now) {
                Some(NodeState::Suspect { .. }) => {
                    self.log.emit(Code::NODE_SUSPECT, &[("node", id as u64), ("conn_lost", 0)])
                }
                Some(NodeState::Dead) => {
                    self.log.emit(Code::NODE_DEAD, &[("node", id as u64)]);
                    self.peers.get_mut(&id).unwrap().conn = None;
                    self.revoke(id);
                }
                _ => {}
            }
        }
        for (node, task, token) in self.table.sweep(LeaseEvent::Expire { now }) {
            self.log.emit(Code::LEASE_EXPIRED, &[("node", node as u64), ("task", task as u64), ("token", token)]);
            if let Some(p) = self.peers.get_mut(&node) {
                p.busy_with = token;
            }
        }
    }

    fn revoke(&mut self, id: u32) {
        for (node, task, token) in self.table.sweep(LeaseEvent::Revoke { node: id }) {
            self.log.emit(Code::LEASE_REVOKED, &[("node", node as u64), ("task", task as u64), ("token", token)]);
        }
    }

    fn acknowledge(&mut self) {
        let durable = self.writer.durable;
        let ready: Vec<_> = self
            .peers
            .iter_mut()
            .filter_map(|(id, p)| p.awaiting_ack.take_if(|a| a.2 <= durable).map(|a| (*id, a)))
            .collect();
        for (id, (task, token, _)) in ready {
            self.send(id, Kind::Ack, task, token, 0);
        }
    }

    fn assign(&mut self, now: u64) {
        let ids: Vec<u32> = self
            .peers
            .iter()
            .filter(|(_, p)| p.node.state() == NodeState::Alive && p.conn.is_some())
            .filter(|(_, p)| p.awaiting_ack.is_none() && p.busy_with == 0)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if self.table.held_by(id).is_some() {
                continue;
            }
            let Some((task, token)) = self.table.grant(id, now) else { return };
            self.log.emit(Code::LEASE_GRANT, &[("node", id as u64), ("task", task as u64), ("token", token)]);
            self.send(id, Kind::Assign, task, token, self.cfg.work_ms);
        }
    }

    fn advance(&mut self) {
        let next = self.state.step(Facts {
            live_workers: self.peers.values().any(|p| p.node.state() == NodeState::Alive),
            all_done: self.table.all_done(),
            durable: self.writer.durable >= self.table.version,
        });
        if next != self.state {
            self.state = next;
            self.log.emit(next.code(), &[]);
        }
    }

    fn send(&mut self, id: u32, kind: Kind, task: u32, token: u64, value: u64) {
        let Some(conn) = self.peers.get_mut(&id).and_then(|p| p.conn.as_mut()) else { return };
        if conn.queue(Frame { kind, node: id, task, token, value }).is_err() {
            self.peers.get_mut(&id).unwrap().conn = None;
        }
    }

    fn flush(&mut self, now: u64) {
        let failed: Vec<u32> = self
            .peers
            .iter_mut()
            .filter_map(|(id, p)| p.conn.as_mut()?.flush().is_err().then_some(*id))
            .collect();
        for id in failed {
            self.drop_conn(id, now);
        }
    }

    fn drop_conn(&mut self, id: u32, now: u64) {
        let peer = self.peers.get_mut(&id).unwrap();
        peer.conn = None;
        let suspect = peer.node.step(NodeEvent::ConnLost, now).is_some();
        self.log.emit(Code::CONN_LOST, &[("node", id as u64)]);
        if suspect {
            self.log.emit(Code::NODE_SUSPECT, &[("node", id as u64), ("conn_lost", 1)]);
        }
    }

    fn finish(mut self, ticker: &mut Ticker) -> i32 {
        self.jitter_us.sort_unstable();
        let text: String = self.jitter_us.iter().map(|j| format!("{j}\n")).collect();
        let _ = std::fs::write(self.cfg.dir.join("jitter_us.txt"), text);
        self.log.emit(
            Code::HEARTBEAT_JITTER,
            &[("samples", self.jitter_us.len() as u64), ("max_us", self.jitter_us.last().copied().unwrap_or(0))],
        );
        let ids: Vec<u32> = self.peers.keys().copied().collect();
        for id in ids {
            self.send(id, Kind::Shutdown, 0, 0, 0);
        }
        for _ in 0..4 {
            let now = ticker.wait().now;
            self.flush(now);
        }
        0
    }
}

pub fn set_nonblocking(f: &impl AsRawFd) -> bool {
    unsafe {
        let flags = libc::fcntl(f.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(f.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_completes_only_after_the_last_checkpoint_is_durable() {
        let facts = |live_workers, all_done, durable| Facts { live_workers, all_done, durable };
        let s = CoordState::Recovering.step(facts(false, false, true));
        assert_eq!(s, CoordState::Waiting);
        let s = s.step(facts(true, false, true));
        assert_eq!(s, CoordState::Running);
        assert_eq!(s.step(facts(false, false, true)), CoordState::Waiting);
        let s = s.step(facts(true, true, false));
        assert_eq!(s, CoordState::Draining);
        let s = s.step(facts(false, true, true));
        assert_eq!(s, CoordState::Complete);
        assert_eq!(s.step(facts(true, false, false)), CoordState::Complete);
    }
}
