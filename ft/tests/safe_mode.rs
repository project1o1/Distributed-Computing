use ppft::checkpoint::Store;
use ppft::events::{Code, Event};
use ppft::lease::Table;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Supervisor {
    child: Child,
    dir: PathBuf,
}

impl Supervisor {
    fn start(dir: PathBuf) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let child = Command::new(env!("CARGO_BIN_EXE_ppft"))
            .args(["supervisor", "--tasks", "8", "--work-ms", "5", "--grace-ms", "100"])
            .args(["--port", &port.to_string(), "--dir"])
            .arg(&dir)
            .spawn()
            .unwrap();
        Supervisor { child, dir }
    }

    fn events(&self) -> Vec<Event> {
        let text = std::fs::read_to_string(self.dir.join("events.jsonl")).unwrap_or_default();
        text.lines().filter_map(Event::parse).collect()
    }

    fn count(&self, code: Code) -> usize {
        self.events().iter().filter(|e| e.code == code).count()
    }

    fn wait_for(&self, code: Code, count: usize) {
        let start = Instant::now();
        while self.count(code) < count {
            assert!(start.elapsed() < Duration::from_secs(8), "no {code:?} x{count}: {:?}", self.events());
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A coordinator outlives its supervisor by design, so the test has to stop it too.
        let last = self.events().into_iter().rfind(|e| matches!(e.code, Code::SUP_SPAWN | Code::COORD_CRASH));
        if let Some(pid) = last.filter(|e| e.code == Code::SUP_SPAWN).and_then(|e| e.get("pid")) {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ppft-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn damage(dir: &Path) {
    for slot in 0..2 {
        std::fs::write(Store::new(dir).path(slot), b"garbage").unwrap();
    }
}

#[test]
fn restart_storm_stops_after_three_restarts() {
    let sup = Supervisor::start(fresh_dir("storm"));
    for start in 1..=4 {
        sup.wait_for(Code::SUP_READY, start);
        let spawn = sup.events().into_iter().rfind(|e| e.code == Code::SUP_SPAWN).unwrap();
        unsafe { libc::kill(spawn.get("pid").unwrap() as i32, libc::SIGKILL) };
    }
    sup.wait_for(Code::SAFE_MODE, 1);
    assert_eq!(sup.count(Code::SUP_SPAWN), 4);
    assert!(Store::new(&sup.dir).newest().unwrap().is_some());
}

#[test]
fn a_crash_before_the_first_checkpoint_is_retried() {
    let dir = fresh_dir("early-crash");
    let blocker = dir.join("ckpt.tmp");
    std::fs::create_dir(&blocker).unwrap();
    let sup = Supervisor::start(dir);
    sup.wait_for(Code::COORD_CRASH, 1);
    std::fs::remove_dir(&blocker).unwrap();
    sup.wait_for(Code::SUP_READY, 1);
    assert_eq!(sup.count(Code::CKPT_NONE_VALID), 0);
}

#[test]
fn two_bad_checkpoints_go_straight_to_safe_mode() {
    let dir = fresh_dir("bad-slots");
    Store::new(&dir).write(1, &Table::new(8)).unwrap();
    damage(&dir);
    let sup = Supervisor::start(dir);
    sup.wait_for(Code::SAFE_MODE, 1);
    assert_eq!(sup.count(Code::SUP_SPAWN), 1);
    assert_eq!(sup.count(Code::CKPT_NONE_VALID), 1);
}
