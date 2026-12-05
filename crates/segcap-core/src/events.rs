//! Cheap integrity facts about an input events file (JSON Lines).
//!
//! The recorder records them when it seals a segment, the uploader sends
//! them with the upload, and the server's verifier recomputes them from
//! the bytes it received. All three use [`JsonlScanner`], so "how many
//! events" means the same thing everywhere: the number of lines that are
//! JSON objects.

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

/// Lines longer than this are counted as invalid without being parsed.
pub const MAX_EVENT_LINE: usize = 1024 * 1024;

/// What a scan found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JsonlSummary {
    /// Lines that are JSON objects.
    pub valid: u64,
    /// Non-empty lines that are not (torn, overlong, not an object).
    pub invalid: u64,
    /// The last `input_logging` event's `enabled`, if the file has one.
    pub last_input_logging: Option<bool>,
    /// The last valid line is an `input_logging` event with
    /// `enabled: false`: logging was paused when the file ended.
    pub ends_paused: bool,
    /// Sum of `count` over `events_dropped` marker lines: events the
    /// recorder says it had to discard while this file was written.
    pub dropped: u64,
}

/// The fields of an event line the scanner cares about. Accepts any JSON
/// object and nothing else.
struct Probe {
    input_logging: Option<bool>,
    dropped: u64,
}

impl<'de> Deserialize<'de> for Probe {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Probe;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Probe, A::Error> {
                #[derive(Deserialize)]
                #[serde(untagged)]
                enum Loose {
                    Bool(bool),
                    Count(u64),
                    Text(String),
                    Other(IgnoredAny),
                }
                let mut kind = String::new();
                let mut enabled = None;
                let mut count = 0;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            if let Loose::Text(t) = map.next_value()? {
                                kind = t;
                            }
                        }
                        "enabled" => {
                            if let Loose::Bool(b) = map.next_value()? {
                                enabled = Some(b);
                            }
                        }
                        "count" => {
                            if let Loose::Count(n) = map.next_value()? {
                                count = n;
                            }
                        }
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(Probe {
                    input_logging: enabled.filter(|_| kind == "input_logging"),
                    dropped: if kind == "events_dropped" { count } else { 0 },
                })
            }
        }
        d.deserialize_map(V)
    }
}

/// Streaming line scanner. Holds at most one line ([`MAX_EVENT_LINE`]) in
/// memory.
#[derive(Default)]
pub struct JsonlScanner {
    buf: Vec<u8>,
    skipping: bool,
    summary: JsonlSummary,
}

impl JsonlScanner {
    pub fn new() -> Self {
        Self::default()
    }

    fn line(&mut self, line: &[u8]) {
        let line = line.trim_ascii();
        if line.is_empty() {
            return;
        }
        match serde_json::from_slice::<Probe>(line) {
            Ok(p) => {
                self.summary.valid += 1;
                if let Some(enabled) = p.input_logging {
                    self.summary.last_input_logging = Some(enabled);
                }
                self.summary.ends_paused = p.input_logging == Some(false);
                self.summary.dropped = self.summary.dropped.saturating_add(p.dropped);
            }
            Err(_) => self.summary.invalid += 1,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        for piece in chunk.split_inclusive(|&b| b == b'\n') {
            let complete = piece.ends_with(b"\n");
            if !self.skipping {
                self.buf.extend_from_slice(piece);
            }
            if complete {
                if !self.skipping {
                    let line = std::mem::take(&mut self.buf);
                    self.line(&line);
                }
                self.skipping = false;
            } else if !self.skipping && self.buf.len() > MAX_EVENT_LINE {
                self.buf.clear();
                self.skipping = true;
                self.summary.invalid += 1;
            }
        }
    }

    /// The summary of the complete lines seen so far.
    pub fn summary(&self) -> JsonlSummary {
        self.summary
    }

    /// The summary so far, counting an unterminated last line.
    pub fn finish(mut self) -> JsonlSummary {
        if !self.skipping {
            let rest = std::mem::take(&mut self.buf);
            self.line(&rest);
        }
        self.summary
    }
}

/// Size, SHA-256 and event count of an events file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsDigest {
    pub size_bytes: u64,
    /// Lowercase hex.
    pub sha256: String,
    /// Lines that are JSON objects.
    pub count: u64,
}

/// Digest and summary of `data`.
pub fn digest_bytes(data: &[u8]) -> (EventsDigest, JsonlSummary) {
    let mut scanner = JsonlScanner::new();
    scanner.feed(data);
    let summary = scanner.finish();
    (
        EventsDigest {
            size_bytes: data.len() as u64,
            sha256: hex::encode(Sha256::digest(data)),
            count: summary.valid,
        },
        summary,
    )
}

/// Digest of the file at `path`, streamed. `Ok(None)`: there is no file.
pub fn digest_file(path: &Path) -> std::io::Result<Option<(EventsDigest, JsonlSummary)>> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut hasher = Sha256::new();
    let mut scanner = JsonlScanner::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        scanner.feed(&buf[..n]);
        size += n as u64;
    }
    let summary = scanner.finish();
    Ok(Some((
        EventsDigest {
            size_bytes: size,
            sha256: hex::encode(hasher.finalize()),
            count: summary.valid,
        },
        summary,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_objects_and_flags_everything_else() {
        let data = b"{\"t_hns\":1,\"type\":\"key\"}\n\n[1,2]\n42\n{\"torn\":\n{\"t_hns\":2,\"type\":7,\"enabled\":\"x\"}";
        let (d, s) = digest_bytes(data);
        assert_eq!(d.size_bytes, data.len() as u64);
        assert_eq!(d.count, 2);
        assert_eq!((s.valid, s.invalid), (2, 3));
        assert_eq!(s.last_input_logging, None);
        assert!(!s.ends_paused);
        assert_eq!(digest_bytes(b"").0.count, 0);
    }

    #[test]
    fn chunk_boundaries_do_not_matter() {
        let data = b"{\"a\":1}\n{\"b\":\"x\\ny\"}\n{\"c\":3}\n";
        let whole = digest_bytes(data).1;
        for step in 1..data.len() {
            let mut s = JsonlScanner::new();
            for c in data.chunks(step) {
                s.feed(c);
            }
            assert_eq!(s.finish(), whole, "chunk size {step}");
        }
        assert_eq!(whole.valid, 3);
    }

    #[test]
    fn tracks_the_input_logging_switch() {
        let on = b"{\"t_hns\":1,\"type\":\"input_logging\",\"enabled\":false}\n{\"t_hns\":2,\"type\":\"input_logging\",\"enabled\":true}\n";
        let s = digest_bytes(on).1;
        assert_eq!(s.last_input_logging, Some(true));
        assert!(!s.ends_paused);
        let off = b"{\"t_hns\":1,\"type\":\"key\"}\n{\"enabled\":false,\"type\":\"input_logging\",\"t_hns\":2}\n";
        let s = digest_bytes(off).1;
        assert_eq!(s.last_input_logging, Some(false));
        assert!(s.ends_paused);
        // `enabled` on another kind of event means nothing.
        let other = b"{\"type\":\"key\",\"enabled\":false}\n";
        assert_eq!(digest_bytes(other).1.last_input_logging, None);
    }

    #[test]
    fn sums_drop_markers() {
        let data = b"{\"type\":\"events_dropped\",\"count\":3}\n{\"type\":\"key\",\"count\":9}\n{\"count\":4,\"type\":\"events_dropped\"}\n{\"type\":\"events_dropped\",\"count\":\"x\"}\n";
        let s = digest_bytes(data).1;
        assert_eq!((s.valid, s.invalid, s.dropped), (4, 0, 7));
    }

    #[test]
    fn overlong_lines_are_invalid_and_bounded() {
        let mut data = vec![b'x'; MAX_EVENT_LINE + 10];
        data.extend_from_slice(b"\n{\"ok\":1}\n");
        let mut s = JsonlScanner::new();
        for c in data.chunks(4096) {
            s.feed(c);
            assert!(s.buf.len() <= MAX_EVENT_LINE + 4096);
        }
        let s = s.finish();
        assert_eq!((s.valid, s.invalid), (1, 1));
    }

    #[test]
    fn file_digest_matches_bytes_and_reports_absence() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("e.jsonl");
        assert!(digest_file(&p).unwrap().is_none());
        let data = b"{\"a\":1}\n{\"b\":2}\n";
        std::fs::write(&p, data).unwrap();
        assert_eq!(digest_file(&p).unwrap().unwrap(), digest_bytes(data));
    }
}
