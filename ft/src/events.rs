use crate::clock::now_ns;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

macro_rules! codes {
    ($($name:ident = $id:literal,)*) => {
        /// `F` codes are faults and `I` codes are normal events.
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Code { $($name,)* }
        impl Code {
            pub fn id(self) -> &'static str { match self { $(Code::$name => $id,)* } }
            pub fn name(self) -> &'static str { match self { $(Code::$name => stringify!($name),)* } }
            fn from_id(id: &str) -> Option<Code> { match id { $($id => Some(Code::$name),)* _ => None } }
        }
    };
}

codes! {
    COORD_RECOVERING = "I100",
    COORD_WAITING = "I101",
    COORD_RUNNING = "I102",
    COORD_DRAINING = "I103",
    COORD_COMPLETE = "I104",
    NODE_ALIVE = "I110",
    LEASE_GRANT = "I120",
    RESULT_ACCEPTED = "I121",
    HEARTBEAT_JITTER = "I130",
    SUP_SPAWN = "I200",
    SUP_READY = "I201",
    SUP_STOPPED = "I202",
    SUP_BEAT_GAP = "I203",
    LINK_UP = "I300",
    NODE_SUSPECT = "F110",
    NODE_DEAD = "F111",
    CONN_LOST = "F112",
    FRAME_INVALID = "F113",
    CONN_REFUSED = "F114",
    LEASE_EXPIRED = "F120",
    LEASE_REVOKED = "F121",
    RESULT_STALE = "F122",
    RESULT_DUPLICATE = "F123",
    CKPT_SLOT_INVALID = "F130",
    CKPT_NONE_VALID = "F131",
    CKPT_IO = "F132",
    COORD_STALL = "F140",
    COORD_BIND = "F141",
    SUP_LOST = "F142",
    COORD_CRASH = "F200",
    COORD_HANG = "F201",
    SAFE_MODE = "F202",
    LINK_DOWN = "F300",
    ASSIGN_DROPPED = "F301",
    GAVE_UP = "F302",
}

/// Appends one JSON object per line. Each line is a single `O_APPEND` write, so processes can share the file.
pub struct Log {
    file: File,
    source: &'static str,
    pub epoch: u32,
}

impl Log {
    pub fn open(path: &Path, source: &'static str) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Log { file, source, epoch: 0 })
    }

    pub fn emit(&mut self, code: Code, fields: &[(&str, u64)]) {
        let mut line = format!(
            "{{\"t_ns\":{},\"src\":\"{}\",\"epoch\":{},\"code\":\"{}\",\"name\":\"{}\"",
            now_ns(),
            self.source,
            self.epoch,
            code.id(),
            code.name()
        );
        for (key, value) in fields {
            line.push_str(&format!(",\"{key}\":{value}"));
        }
        line.push_str("}\n");
        // Losing a log line must not stop the control loop.
        let _ = self.file.write_all(line.as_bytes());
    }
}

#[derive(Clone, Debug)]
pub struct Event {
    pub t: u64,
    pub code: Code,
    fields: Vec<(String, u64)>,
}

impl Event {
    /// Parses only what `Log::emit` writes: a flat object with no commas or colons inside strings.
    pub fn parse(line: &str) -> Option<Event> {
        let body = line.trim().strip_prefix('{')?.strip_suffix('}')?;
        let mut code = None;
        let mut fields = Vec::new();
        for pair in body.split(',') {
            let (key, value) = pair.split_once(':')?;
            let key = key.trim_matches('"');
            match value.parse::<u64>() {
                Ok(n) => fields.push((key.to_string(), n)),
                Err(_) if key == "code" => code = Code::from_id(value.trim_matches('"')),
                Err(_) => {}
            }
        }
        let t = fields.iter().find(|(k, _)| k == "t_ns")?.1;
        Some(Event { t, code: code?, fields })
    }

    pub fn get(&self, key: &str) -> Option<u64> {
        self.fields.iter().find(|(k, _)| k == key).map(|(_, v)| *v)
    }
}
