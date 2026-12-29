use crate::config::{HEARTBEAT_NS, K_MISSES};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeState {
    Alive,
    Suspect { since: u64 },
    Dead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeEvent {
    Hello,
    Frame,
    ConnLost,
    Tick,
}

/// The coordinator's view of one worker process.
#[derive(Debug)]
pub struct Node {
    pub incarnation: u64,
    state: NodeState,
    last_seen: u64,
    grace: u64,
}

impl Node {
    pub fn new(incarnation: u64, now: u64, grace: u64) -> Self {
        Node { incarnation, state: NodeState::Alive, last_seen: now, grace }
    }

    pub fn state(&self) -> NodeState {
        self.state
    }

    /// Applies one event and returns the new state if it changed.
    pub fn step(&mut self, event: NodeEvent, now: u64) -> Option<NodeState> {
        use NodeEvent::*;
        use NodeState::*;
        let next = match (self.state, event) {
            (_, Hello) => Alive,
            (Alive | Suspect { .. }, Frame) => Alive,
            (Alive, ConnLost) => Suspect { since: now },
            (Alive, Tick) if now.saturating_sub(self.last_seen) > K_MISSES * HEARTBEAT_NS => {
                Suspect { since: now }
            }
            (Suspect { since }, Tick) if now.saturating_sub(since) > self.grace => Dead,
            (state, _) => state,
        };
        if matches!(event, Hello | Frame) {
            self.last_seen = now;
        }
        let changed = next != self.state;
        self.state = next;
        changed.then_some(next)
    }

    /// The coordinator itself stalled for `gap`, so that silence is not evidence against the worker.
    pub fn excuse(&mut self, gap: u64, now: u64) {
        self.last_seen = (self.last_seen + gap).min(now);
        if let NodeState::Suspect { since } = &mut self.state {
            *since = (*since + gap).min(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MS;

    const GRACE: u64 = 80 * MS;

    #[test]
    fn silence_goes_suspect_then_dead_and_only_hello_revives() {
        let mut n = Node::new(1, 0, GRACE);
        assert_eq!(n.step(NodeEvent::Tick, 150 * MS), None);
        assert_eq!(n.step(NodeEvent::Tick, 151 * MS), Some(NodeState::Suspect { since: 151 * MS }));
        assert_eq!(n.step(NodeEvent::Tick, 231 * MS), None);
        assert_eq!(n.step(NodeEvent::Tick, 232 * MS), Some(NodeState::Dead));
        assert_eq!(n.step(NodeEvent::Frame, 233 * MS), None);
        assert_eq!(n.step(NodeEvent::Hello, 234 * MS), Some(NodeState::Alive));
    }

    #[test]
    fn slow_is_not_dead() {
        let mut n = Node::new(1, 0, GRACE);
        n.step(NodeEvent::Tick, 160 * MS);
        assert_eq!(n.step(NodeEvent::Frame, 200 * MS), Some(NodeState::Alive));
        assert_eq!(n.step(NodeEvent::Tick, 300 * MS), None);
    }

    #[test]
    fn a_coordinator_stall_is_not_blamed_on_the_worker() {
        let mut n = Node::new(1, 0, GRACE);
        n.excuse(400 * MS, 410 * MS);
        assert_eq!(n.step(NodeEvent::Tick, 410 * MS), None);
    }
}
