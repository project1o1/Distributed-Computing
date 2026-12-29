use crate::config::LEASE_NS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lease {
    Pending,
    Leased { node: u32, token: u64, deadline: u64 },
    Done { token: u64, value: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseEvent {
    Grant { node: u32, token: u64, deadline: u64 },
    Expire { now: u64 },
    Revoke { node: u32 },
    Complete { token: u64, value: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The token does not belong to the current lease.
    Stale,
    /// The same result was already counted.
    Duplicate,
    /// The event has no effect in this state.
    Ignored,
}

impl Lease {
    pub fn step(self, event: LeaseEvent) -> Result<Lease, Refused> {
        use Lease::*;
        use LeaseEvent::*;
        match (self, event) {
            (Pending, Grant { node, token, deadline }) => Ok(Leased { node, token, deadline }),
            (Leased { deadline, .. }, Expire { now }) if now >= deadline => Ok(Pending),
            (Leased { node: held_by, .. }, Revoke { node }) if held_by == node => Ok(Pending),
            (Leased { token: held, .. }, Complete { token, value }) if held == token => {
                Ok(Done { token, value })
            }
            (Done { token: counted, .. }, Complete { token, .. }) if counted == token => {
                Err(Refused::Duplicate)
            }
            (_, Complete { .. }) => Err(Refused::Stale),
            _ => Err(Refused::Ignored),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub lease: Lease,
    /// Times a result was added to `Table::sum`. Counted apart from `lease` so an audit can catch a double count.
    pub applied: u32,
    /// Table version that first contained this result. Zero after a restore, because it is already on disk.
    pub done_version: u64,
}

/// All tasks, the fencing counter and the running total.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub epoch: u32,
    issued: u32,
    pub tasks: Vec<Task>,
    pub sum: u64,
    pub version: u64,
}

impl Table {
    pub fn new(tasks: usize) -> Self {
        let task = Task { lease: Lease::Pending, applied: 0, done_version: 0 };
        Table { epoch: 0, issued: 0, tasks: vec![task; tasks], sum: 0, version: 0 }
    }

    /// Tokens carry the epoch in the high half, so every token from this incarnation exceeds all earlier ones.
    fn next_token(&mut self) -> u64 {
        self.issued = self.issued.checked_add(1).expect("fencing counter exhausted");
        (self.epoch as u64) << 32 | self.issued as u64
    }

    pub fn grant(&mut self, node: u32, now: u64) -> Option<(u32, u64)> {
        let id = self.tasks.iter().position(|t| t.lease == Lease::Pending)?;
        let token = self.next_token();
        let event = LeaseEvent::Grant { node, token, deadline: now + LEASE_NS };
        self.tasks[id].lease = self.tasks[id].lease.step(event).ok()?;
        Some((id as u32, token))
    }

    pub fn complete(&mut self, id: u32, token: u64, value: u64) -> Result<(), Refused> {
        let task = self.tasks.get_mut(id as usize).ok_or(Refused::Stale)?;
        task.lease = task.lease.step(LeaseEvent::Complete { token, value })?;
        task.applied += 1;
        self.sum = self.sum.wrapping_add(value);
        self.version += 1;
        task.done_version = self.version;
        Ok(())
    }

    pub fn held_by(&self, node: u32) -> Option<(u32, u64)> {
        self.tasks.iter().enumerate().find_map(|(id, t)| match t.lease {
            Lease::Leased { node: n, token, .. } if n == node => Some((id as u32, token)),
            _ => None,
        })
    }

    /// Applies `event` to every task and returns the leases it ended as (node, task, token).
    pub fn sweep(&mut self, event: LeaseEvent) -> Vec<(u32, u32, u64)> {
        let mut ended = Vec::new();
        for (id, task) in self.tasks.iter_mut().enumerate() {
            if let Lease::Leased { node, token, .. } = task.lease {
                if let Ok(next) = task.lease.step(event) {
                    task.lease = next;
                    ended.push((node, id as u32, token));
                }
            }
        }
        ended
    }

    pub fn all_done(&self) -> bool {
        self.tasks.iter().all(|t| matches!(t.lease, Lease::Done { .. }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_result_from_a_revoked_lease_is_never_counted() {
        let mut t = Table::new(1);
        let (id, old) = t.grant(1, 0).unwrap();
        assert_eq!(t.sweep(LeaseEvent::Revoke { node: 1 }), vec![(1, id, old)]);
        assert_eq!(t.complete(id, old, 7), Err(Refused::Stale));
        let (_, new) = t.grant(2, 0).unwrap();
        assert!(new > old);
        assert_eq!(t.complete(id, old, 7), Err(Refused::Stale));
        assert_eq!(t.complete(id, new, 7), Ok(()));
        assert_eq!(t.complete(id, new, 7), Err(Refused::Duplicate));
        assert_eq!(t.complete(id, old, 7), Err(Refused::Stale));
        assert_eq!((t.tasks[0].applied, t.sum), (1, 7));
    }

    #[test]
    fn expiry_requeues_only_overdue_leases() {
        let mut t = Table::new(2);
        t.grant(1, 0).unwrap();
        t.grant(2, 10).unwrap();
        assert_eq!(t.sweep(LeaseEvent::Expire { now: LEASE_NS }).len(), 1);
        assert_eq!(t.held_by(1), None);
        assert!(t.held_by(2).is_some());
    }

    #[test]
    fn a_new_epoch_outranks_every_older_token() {
        let mut t = Table::new(3);
        t.epoch = 1;
        t.grant(1, 0);
        let (_, old) = t.grant(2, 0).unwrap();
        let mut restarted = Table::new(3);
        restarted.epoch = 2;
        assert!(restarted.grant(1, 0).unwrap().1 > old);
    }
}
