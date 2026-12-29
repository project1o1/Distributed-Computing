use crate::config::OUT_QUEUE_FRAMES;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;

pub const FRAME_LEN: usize = 32;
const MAGIC: [u8; 3] = [b'P', b'P', 1];

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Worker to coordinator. `value` is the incarnation, `token` the lease it still holds or zero.
    Hello = 1,
    Welcome,
    /// `token` is the lease the worker is busy with or zero.
    Heartbeat,
    HeartbeatEcho,
    /// `value` is the simulated work time in milliseconds.
    Assign,
    Result,
    /// The result is on disk.
    Ack,
    Reject,
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub node: u32,
    pub task: u32,
    pub token: u64,
    pub value: u64,
}

impl Frame {
    pub fn encode(&self) -> [u8; FRAME_LEN] {
        let mut b = [0u8; FRAME_LEN];
        b[..3].copy_from_slice(&MAGIC);
        b[3] = self.kind as u8;
        b[4..8].copy_from_slice(&self.node.to_le_bytes());
        b[8..12].copy_from_slice(&self.task.to_le_bytes());
        b[12..20].copy_from_slice(&self.token.to_le_bytes());
        b[20..28].copy_from_slice(&self.value.to_le_bytes());
        let crc = crc32(&b[..28]);
        b[28..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8; FRAME_LEN]) -> Option<Frame> {
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        if b[..3] != MAGIC || crc32(&b[..28]) != u32_at(28) {
            return None;
        }
        use Kind::*;
        let kind = [Hello, Welcome, Heartbeat, HeartbeatEcho, Assign, Result, Ack, Reject, Shutdown]
            .into_iter()
            .find(|k| *k as u8 == b[3])?;
        Some(Frame { kind, node: u32_at(4), task: u32_at(8), token: u64_at(12), value: u64_at(20) })
    }
}

#[derive(Debug)]
pub enum LinkError {
    Closed,
    BadFrame,
    QueueFull,
}

/// A non-blocking framed connection. The input buffer and the output queue both have fixed capacity.
pub struct Conn {
    stream: TcpStream,
    input: [u8; FRAME_LEN * 64],
    filled: usize,
    output: VecDeque<[u8; FRAME_LEN]>,
    sent: usize,
}

impl Conn {
    pub fn new(stream: TcpStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        Ok(Conn {
            stream,
            input: [0; FRAME_LEN * 64],
            filled: 0,
            output: VecDeque::with_capacity(OUT_QUEUE_FRAMES),
            sent: 0,
        })
    }

    /// Reads at most one buffer of frames. Frames received before an error are returned with it.
    pub fn poll(&mut self) -> (Vec<Frame>, Option<LinkError>) {
        let mut error = None;
        while self.filled < self.input.len() {
            match self.stream.read(&mut self.input[self.filled..]) {
                Ok(0) => {
                    error = Some(LinkError::Closed);
                    break;
                }
                Ok(n) => self.filled += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => {
                    error = Some(LinkError::Closed);
                    break;
                }
            }
        }
        let whole = self.filled / FRAME_LEN * FRAME_LEN;
        let mut frames = Vec::new();
        for chunk in self.input[..whole].as_chunks::<FRAME_LEN>().0 {
            match Frame::decode(chunk) {
                Some(f) => frames.push(f),
                None => {
                    error = Some(LinkError::BadFrame);
                    break;
                }
            }
        }
        self.input.copy_within(whole..self.filled, 0);
        self.filled -= whole;
        (frames, error)
    }

    pub fn queue(&mut self, frame: Frame) -> Result<(), LinkError> {
        if self.output.len() == OUT_QUEUE_FRAMES {
            return Err(LinkError::QueueFull);
        }
        self.output.push_back(frame.encode());
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), LinkError> {
        while let Some(front) = self.output.front() {
            match self.stream.write(&front[self.sent..]) {
                Ok(0) => return Err(LinkError::Closed),
                Ok(n) => {
                    self.sent += n;
                    if self.sent == FRAME_LEN {
                        self.output.pop_front();
                        self.sent = 0;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(LinkError::Closed),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_any_flipped_bit_is_rejected() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let f = Frame { kind: Kind::Result, node: 3, task: 9, token: 1 << 40, value: u64::MAX };
        let good = f.encode();
        assert_eq!(Frame::decode(&good), Some(f));
        for bit in 0..FRAME_LEN * 8 {
            let mut bad = good;
            bad[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(Frame::decode(&bad), None, "bit {bit}");
        }
    }

    #[test]
    fn output_queue_is_bounded() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = Conn::new(TcpStream::connect(l.local_addr().unwrap()).unwrap()).unwrap();
        let f = Frame { kind: Kind::Welcome, node: 0, task: 0, token: 0, value: 0 };
        for _ in 0..OUT_QUEUE_FRAMES {
            c.queue(f).unwrap();
        }
        assert!(matches!(c.queue(f), Err(LinkError::QueueFull)));
    }
}
