//! Structured JSONL event log (DESIGN §8). Event schema FROZEN at interface-freeze commit.
//!
//! All timestamps are CLOCK_MONOTONIC nanoseconds. Network namespaces on one host share this
//! clock, so cross-process differences (e.g. publish -> receive) are exact.

use serde::Serialize;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;

/// CLOCK_MONOTONIC in nanoseconds.
pub fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid pointer to a timespec; CLOCK_MONOTONIC is always supported on Linux.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum Event {
    RunStart {
        role: String,
        peer_id: u32,
        transport: String,
        config_hash: String,
    },
    Join,
    Publish {
        seq: u32,
        size: u32,
    },
    ConnUp {
        remote: u32,
        method: String,
        handshake_ns: u64,
        initiator: bool,
    },
    ConnDown {
        remote: u32,
        reason: String,
    },
    Punch {
        remote: u32,
        nat_pair: String,
        transport: String,
        result: String,
        elapsed_ns: u64,
    },
    Req {
        seq: u32,
        to: u32,
    },
    ReqTimeout {
        seq: u32,
        to: u32,
    },
    ChunkRx {
        seq: u32,
        from: u32,
        size: u32,
        pub_ns: u64,
        sent_ns: u64,
        hop: u8,
        dup: bool,
    },
    CtrlRx {
        #[serde(rename = "type")]
        ty: String,
        from: u32,
        sent_ns: u64,
    },
    PlayStart {
        seq: u32,
    },
    Play {
        seq: u32,
    },
    StallStart {
        seq: u32,
    },
    StallEnd {
        seq: u32,
    },
    Bytes {
        neighbor: u32,
        ctrl_tx: u64,
        ctrl_rx: u64,
        data_tx: u64,
        data_rx: u64,
        relayed: u64,
    },
    RunEnd,
}

#[derive(Serialize)]
struct Line<'a> {
    t: u64,
    node: &'a str,
    #[serde(flatten)]
    ev: &'a Event,
}

/// Thread-safe buffered JSONL writer. Cheap enough to call from async code.
pub struct EventLog {
    node: String,
    w: Mutex<Box<dyn Write + Send>>,
}

impl EventLog {
    pub fn create(path: &Path, node: &str) -> std::io::Result<Self> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let f = File::create(path)?;
        Ok(Self::from_writer(
            Box::new(BufWriter::with_capacity(1 << 16, f)),
            node,
        ))
    }
    pub fn from_writer(w: Box<dyn Write + Send>, node: &str) -> Self {
        Self {
            node: node.to_string(),
            w: Mutex::new(w),
        }
    }
    /// A log that discards everything (tests).
    pub fn sink() -> Self {
        Self::from_writer(Box::new(std::io::sink()), "sink")
    }
    pub fn emit(&self, ev: Event) {
        self.emit_at(now_ns(), ev)
    }
    pub fn emit_at(&self, t: u64, ev: Event) {
        let line = Line {
            t,
            node: &self.node,
            ev: &ev,
        };
        let mut s = serde_json::to_vec(&line).expect("event serializes");
        s.push(b'\n');
        let mut w = self.w.lock().unwrap();
        let _ = w.write_all(&s);
    }
    pub fn flush(&self) {
        let _ = self.w.lock().unwrap().flush();
    }
}

impl Drop for EventLog {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn monotonic_increases() {
        let a = now_ns();
        let b = now_ns();
        assert!(b >= a && a > 0);
    }

    #[test]
    fn jsonl_shape() {
        let buf = Shared::default();
        let log = EventLog::from_writer(Box::new(buf.clone()), "p3");
        log.emit_at(
            42,
            Event::ChunkRx {
                seq: 1,
                from: 2,
                size: 3,
                pub_ns: 4,
                sent_ns: 5,
                hop: 1,
                dup: false,
            },
        );
        log.emit_at(
            43,
            Event::CtrlRx {
                ty: "request".into(),
                from: 1,
                sent_ns: 9,
            },
        );
        log.emit_at(44, Event::RunEnd);
        let s = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<serde_json::Value> = s
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["ev"], "chunk_rx");
        assert_eq!(lines[0]["t"], 42);
        assert_eq!(lines[0]["node"], "p3");
        assert_eq!(lines[0]["hop"], 1);
        assert_eq!(lines[1]["type"], "request");
        assert_eq!(lines[2]["ev"], "run_end");
    }
}
