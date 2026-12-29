use crate::config::MAX_TASKS;
use crate::lease::{Lease, Table, Task};
use crate::wire::crc32;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"PPFTCK01";
const HEADER: usize = 8 + 8 + 4 + 4 + 8;
const PER_TASK: usize = 1 + 4 + 8 + 8;

/// Leases are left out on purpose: after a restart every unfinished task goes back to pending.
pub fn encode(seq: u64, table: &Table) -> Vec<u8> {
    let mut b = Vec::with_capacity(HEADER + table.tasks.len() * PER_TASK + 4);
    b.extend_from_slice(MAGIC);
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(&table.epoch.to_le_bytes());
    b.extend_from_slice(&(table.tasks.len() as u32).to_le_bytes());
    b.extend_from_slice(&table.sum.to_le_bytes());
    for t in &table.tasks {
        let (done, token, value) = match t.lease {
            Lease::Done { token, value } => (1, token, value),
            _ => (0, 0, 0),
        };
        b.push(done);
        b.extend_from_slice(&t.applied.to_le_bytes());
        b.extend_from_slice(&token.to_le_bytes());
        b.extend_from_slice(&value.to_le_bytes());
    }
    let crc = crc32(&b);
    b.extend_from_slice(&crc.to_le_bytes());
    b
}

pub fn decode(b: &[u8]) -> Option<(u64, Table)> {
    let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
    let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    if b.len() < HEADER + 4 || &b[..8] != MAGIC || crc32(&b[..b.len() - 4]) != u32_at(b.len() - 4) {
        return None;
    }
    let count = u32_at(20) as usize;
    if count > MAX_TASKS || b.len() != HEADER + count * PER_TASK + 4 {
        return None;
    }
    let mut table = Table::new(count);
    table.epoch = u32_at(16);
    table.sum = u64_at(24);
    for (i, task) in table.tasks.iter_mut().enumerate() {
        let at = HEADER + i * PER_TASK;
        let lease = match b[at] {
            1 => Lease::Done { token: u64_at(at + 5), value: u64_at(at + 13) },
            _ => Lease::Pending,
        };
        *task = Task { lease, applied: u32_at(at + 1), done_version: 0 };
    }
    Some((seq_of(b), table))
}

fn seq_of(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[8..16].try_into().unwrap())
}

/// Two slots, `ckpt.a` and `ckpt.b`. Even sequence numbers go to A and odd ones to B.
#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

pub enum Slot {
    Missing,
    Invalid,
    Valid(u64, Table),
}

impl Store {
    pub fn new(dir: &Path) -> Self {
        Store { dir: dir.to_path_buf() }
    }

    pub fn path(&self, slot: u64) -> PathBuf {
        self.dir.join(if slot % 2 == 0 { "ckpt.a" } else { "ckpt.b" })
    }

    pub fn write(&self, seq: u64, table: &Table) -> io::Result<()> {
        let target = self.path(seq);
        let temp = target.with_extension("tmp");
        let mut f = File::create(&temp)?;
        f.write_all(&encode(seq, table))?;
        f.sync_all()?;
        fs::rename(&temp, &target)?;
        File::open(&self.dir)?.sync_all()
    }

    pub fn read(&self) -> io::Result<[Slot; 2]> {
        let slot = |i: u64| match fs::read(self.path(i)) {
            Ok(b) => Ok(match decode(&b) {
                Some((seq, table)) if seq % 2 == i => Slot::Valid(seq, table),
                _ => Slot::Invalid,
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Slot::Missing),
            Err(e) => Err(e),
        };
        Ok([slot(0)?, slot(1)?])
    }

    pub fn newest(&self) -> io::Result<Option<(u64, Table)>> {
        Ok(newest(self.read()?))
    }
}

pub fn newest(slots: [Slot; 2]) -> Option<(u64, Table)> {
    slots
        .into_iter()
        .filter_map(|s| match s {
            Slot::Valid(seq, table) => Some((seq, table)),
            _ => None,
        })
        .max_by_key(|(seq, _)| *seq)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Table {
        let mut t = Table::new(3);
        t.epoch = 4;
        let (id, token) = t.grant(1, 0).unwrap();
        t.complete(id, token, 99).unwrap();
        t.grant(2, 0).unwrap();
        t
    }

    #[test]
    fn restore_keeps_results_and_requeues_open_leases() {
        let (seq, t) = decode(&encode(7, &table())).unwrap();
        assert_eq!((seq, t.epoch, t.sum, t.tasks[0].applied), (7, 4, 99, 1));
        assert!(matches!(t.tasks[0].lease, Lease::Done { value: 99, .. }));
        assert_eq!(t.tasks[1].lease, Lease::Pending);
    }

    #[test]
    fn flipped_or_truncated_bytes_are_rejected() {
        let good = encode(7, &table());
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0x10;
            assert!(decode(&bad).is_none(), "byte {i}");
            assert!(decode(&good[..i]).is_none(), "length {i}");
        }
    }

    #[test]
    fn corrupt_newest_slot_falls_back_to_the_older_one() {
        let dir = std::env::temp_dir().join(format!("ppft-ckpt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let store = Store::new(&dir);
        store.write(10, &table()).unwrap();
        store.write(11, &table()).unwrap();
        assert_eq!(store.newest().unwrap().unwrap().0, 11);
        fs::write(store.path(11), b"garbage").unwrap();
        assert_eq!(store.newest().unwrap().unwrap().0, 10);
        fs::write(store.path(10), b"").unwrap();
        assert!(store.newest().unwrap().is_none());
        fs::remove_dir_all(&dir).unwrap();
    }
}
