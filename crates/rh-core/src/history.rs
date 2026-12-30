//! The lamp's history on disk: one JSON line each time what the lamp says
//! changes, in `$ROUNDHOUSE_STATE_DIR/history.jsonl`. It survives restarts,
//! so "what happened while I was away" has an answer, and it is what the
//! Timeline tab will read.
//!
//! The file is capped: past 1 MiB it moves to `history.1.jsonl` (replacing
//! the one before) and a new file starts. A line is a few hundred bytes, so
//! that is thousands of changes.

use crate::model::{Level, Reason, Snapshot};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const CAP: u64 = 1 << 20;
const TAIL_CHUNK: u64 = 8192;

/// One change of the lamp.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    /// Unix seconds.
    pub t: f64,
    pub level: Level,
    pub reasons: Vec<EntryReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acked: Vec<EntryReason>,
    #[serde(default)]
    pub session: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EntryReason {
    pub key: String,
    pub level: Level,
    pub text: String,
}

pub fn file() -> PathBuf {
    crate::paths::state_dir().join("history.jsonl")
}

fn rotated(path: &Path) -> PathBuf {
    path.with_file_name("history.1.jsonl")
}

struct LastState {
    level: Level,
    session: bool,
    reasons: Vec<(String, Level)>,
    acked: Vec<(String, Level)>,
}

impl LastState {
    fn from_snap(s: &Snapshot) -> Self {
        Self {
            level: s.lamp.level,
            session: s.session.is_some(),
            reasons: s
                .lamp
                .reasons
                .iter()
                .map(|r| (r.key.clone(), r.level))
                .collect(),
            acked: s
                .lamp
                .acked
                .iter()
                .map(|r| (r.key.clone(), r.level))
                .collect(),
        }
    }

    fn matches_snap(&self, s: &Snapshot) -> bool {
        self.level == s.lamp.level
            && self.session == s.session.is_some()
            && self.reasons.len() == s.lamp.reasons.len()
            && self.acked.len() == s.lamp.acked.len()
            && self
                .reasons
                .iter()
                .zip(&s.lamp.reasons)
                .all(|((k, l), r)| *l == r.level && k == &r.key)
            && self
                .acked
                .iter()
                .zip(&s.lamp.acked)
                .all(|((k, l), r)| *l == r.level && k == &r.key)
    }

    fn matches_entry(&self, e: &Entry) -> bool {
        self.level == e.level
            && self.session == e.session
            && self.reasons.len() == e.reasons.len()
            && self.acked.len() == e.acked.len()
            && self
                .reasons
                .iter()
                .zip(&e.reasons)
                .all(|((k, l), r)| *l == r.level && k == &r.key)
            && self
                .acked
                .iter()
                .zip(&e.acked)
                .all(|((k, l), r)| *l == r.level && k == &r.key)
    }
}

/// Writes a line when the lamp's state changes: its level, which rules are
/// lit at which level, or the session. A reason's numbers changing
/// ("87°C" to "88°C") is not a change.
#[derive(Default)]
pub struct Recorder {
    last: Option<LastState>,
    path: Option<PathBuf>,
}

fn last_entry_in(path: &Path) -> Option<Entry> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut end = len;
    let mut chunk_size = TAIL_CHUNK;
    let mut carry = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(chunk_size);
        let to_read = (end - start) as usize;
        let mut buf = vec![0u8; to_read];
        f.seek(SeekFrom::Start(start)).ok()?;
        f.read_exact(&mut buf).ok()?;
        if !carry.is_empty() {
            buf.extend_from_slice(&carry);
            carry.clear();
        }
        // If we did not start at byte 0, defer the leading partial line until
        // the next chunk backwards completes it.
        let slice = if start > 0 {
            match buf.iter().position(|&b| b == b'\n') {
                Some(nl) => {
                    carry.extend_from_slice(&buf[..nl]);
                    &buf[nl + 1..]
                }
                None => {
                    carry = buf;
                    end = start;
                    chunk_size = (chunk_size * 2).min(CAP);
                    continue;
                }
            }
        } else {
            &buf[..]
        };
        if let Ok(text) = std::str::from_utf8(slice) {
            if let Some(e) = text
                .lines()
                .rev()
                .find_map(|l| serde_json::from_str::<Entry>(l).ok())
            {
                return Some(e);
            }
        } else {
            for line in slice.rsplit(|&b| b == b'\n') {
                if !line.is_empty() {
                    if let Ok(e) = serde_json::from_slice::<Entry>(line) {
                        return Some(e);
                    }
                }
            }
        }
        end = start;
        chunk_size = (chunk_size * 2).min(CAP);
    }
    None
}

/// The most recent valid entry from `path`, falling back to the rotated file.
pub fn last_entry(path: &Path) -> Option<Entry> {
    last_entry_in(path).or_else(|| last_entry_in(&rotated(path)))
}

impl Recorder {
    pub fn new() -> Recorder {
        Recorder::default()
    }

    /// Records into `path` instead of the state directory (tests).
    pub fn at(path: PathBuf) -> Recorder {
        Recorder {
            last: None,
            path: Some(path),
        }
    }

    /// `settling` is true while a daemon that just started has not heard from
    /// everything yet (other machines, units, temperatures still in their
    /// attack). What it is missing then is not news, so the first entry waits.
    pub fn record(&mut self, s: &Snapshot, settling: bool) {
        if self.last.as_ref().is_some_and(|l| l.matches_snap(s)) {
            return;
        }
        let path = self.path.as_deref();
        let owned_path;
        let path = match path {
            Some(p) => p,
            None => {
                owned_path = file();
                &owned_path
            }
        };
        // The first sample after a start is skipped only when it matches the
        // last entry on disk, or when both disk and now are plain calm.
        let first = self.last.is_none();
        let state = LastState::from_snap(s);
        if first {
            let prev = last_entry(path);
            if prev.as_ref().is_some_and(|p| state.matches_entry(p)) {
                self.last = Some(state);
                return;
            }
            if settling && prev.as_ref().is_some_and(|p| p.session == state.session) {
                return;
            }
            let now_plain =
                s.lamp.level == Level::Calm && s.lamp.acked.is_empty() && s.session.is_none();
            let prev_plain = prev
                .as_ref()
                .is_none_or(|p| p.level == Level::Calm && p.acked.is_empty() && !p.session);
            if now_plain && prev_plain {
                self.last = Some(state);
                return;
            }
        }
        self.last = Some(state);
        let to_entry = |r: &Reason| EntryReason {
            key: r.key.clone(),
            level: r.level,
            text: r.text.clone(),
        };
        let e = Entry {
            t: s.now,
            level: s.lamp.level,
            reasons: s.lamp.reasons.iter().map(to_entry).collect(),
            acked: s.lamp.acked.iter().map(to_entry).collect(),
            session: s.session.is_some(),
        };
        let _ = append(path, &e);
    }
}

fn append(path: &Path, e: &Entry) -> std::io::Result<()> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > CAP) {
        std::fs::rename(path, rotated(path))?;
    }
    let mut f = crate::paths::open_private_append(path)?;
    let mut line = serde_json::to_string(e).map_err(std::io::Error::other)?;
    line.push('\n');
    f.write_all(line.as_bytes())
}

#[derive(Deserialize)]
struct OnlyT {
    t: f64,
}

fn quick_t_bytes(line: &[u8]) -> Option<f64> {
    if let Some(rest) = line.strip_prefix(b"{\"t\":") {
        let end = rest
            .iter()
            .position(|&b| b == b',' || b == b'}' || b.is_ascii_whitespace())?;
        if let Ok(s) = std::str::from_utf8(&rest[..end]) {
            if let Ok(v) = s.parse::<f64>() {
                return Some(v);
            }
        }
    }
    serde_json::from_slice::<OnlyT>(line).ok().map(|x| x.t)
}

fn process_line(line: &[u8], since: f64, out: &mut Vec<Entry>) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.is_empty() {
        return;
    }
    if since > 0.0 && quick_t_bytes(line).is_some_and(|t| t < since) {
        return;
    }
    if let Ok(e) = serde_json::from_slice::<Entry>(line) {
        if e.t >= since {
            out.push(e);
        }
    }
}

fn read_file_fast_since(path: &Path, since: f64, out: &mut Vec<Entry>) {
    let Ok(mut f) = std::fs::File::open(path) else {
        return;
    };
    const CHUNK: usize = 64 * 1024;
    let mut buf = vec![0u8; CHUNK];
    let mut carry = Vec::with_capacity(512);
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let mut slice = &buf[..n];
        while let Some(pos) = memchr::memchr(b'\n', slice) {
            if carry.is_empty() {
                process_line(&slice[..pos], since, out);
            } else {
                carry.extend_from_slice(&slice[..pos]);
                process_line(&carry, since, out);
                carry.clear();
            }
            slice = &slice[pos + 1..];
        }
        if !slice.is_empty() {
            carry.extend_from_slice(slice);
        }
    }
    if !carry.is_empty() {
        process_line(&carry, since, out);
    }
}

/// Every entry at or after `since` (Unix seconds), oldest first, from the
/// rotated file and the current one. Lines that do not parse are skipped.
pub fn read(path: &Path, since: f64) -> Vec<Entry> {
    let mut out = Vec::new();
    let rot = rotated(path);
    read_file_fast_since(&rot, since, &mut out);
    read_file_fast_since(path, since, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Reason;

    fn snap(t: f64, level: Level, text: &str) -> Snapshot {
        let mut s = Snapshot {
            now: t,
            ..Default::default()
        };
        s.lamp.level = level;
        if level != Level::Calm {
            s.lamp.reasons.push(Reason {
                level,
                text: text.into(),
                tab: "machine".into(),
                key: "cpu.temp".into(),
                ..Default::default()
            });
        }
        s
    }

    #[test]
    fn records_changes_only() {
        let dir = std::env::temp_dir().join(format!("rh-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("history.jsonl");
        let mut r = Recorder::at(path.clone());
        r.record(&snap(1.0, Level::Calm, ""), false);
        r.record(
            &snap(2.0, Level::HeadsUp, "CPU is at 87°C (limit 95°C)"),
            false,
        );
        r.record(
            &snap(3.0, Level::HeadsUp, "CPU is at 88°C (limit 95°C)"),
            false,
        );
        r.record(&snap(4.0, Level::Calm, ""), false);
        let all = read(&path, 0.0);
        // The calm start is not an event; the second reading is the same
        // state with another number.
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].reasons[0].text, "CPU is at 87°C (limit 95°C)");
        assert_eq!(all[1].level, Level::Calm);
        assert_eq!(read(&path, 3.5).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_past_the_cap() {
        let dir = std::env::temp_dir().join(format!("rh-history-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.jsonl");
        std::fs::write(&path, vec![b'\n'; (CAP + 1) as usize]).unwrap();
        let mut r = Recorder::at(path.clone());
        r.record(
            &snap(5.0, Level::Act, "CPU is slowing itself down for heat"),
            false,
        );
        assert!(rotated(&path).exists());
        assert_eq!(read(&path, 0.0).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_recovery_after_restart_and_acked_transitions() {
        let dir = std::env::temp_dir().join(format!("rh-history-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("history.jsonl");
        let mut r1 = Recorder::at(path.clone());
        r1.record(
            &snap(1.0, Level::HeadsUp, "CPU is at 87°C (limit 95°C)"),
            false,
        );

        // Acknowledging the reason logs a distinct entry rather than plain calm.
        let mut acked = snap(2.0, Level::Calm, "");
        acked.lamp.acked.push(Reason {
            level: Level::HeadsUp,
            text: "CPU is at 87°C (limit 95°C)".into(),
            tab: "machine".into(),
            key: "cpu.temp".into(),
            ..Default::default()
        });
        r1.record(&acked, false);
        let all = read(&path, 0.0);
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].acked.len(), 1);

        // Restarting when now calm records the recovery instead of leaving the
        // prior non-calm entry open forever.
        let mut r2 = Recorder::at(path.clone());
        r2.record(&snap(10.0, Level::Calm, ""), false);
        let all = read(&path, 0.0);
        assert_eq!(all.len(), 3);
        assert_eq!(all[2].level, Level::Calm);
        assert!(all[2].acked.is_empty());

        // Restarting again while still plain calm adds nothing.
        let mut r3 = Recorder::at(path.clone());
        r3.record(&snap(20.0, Level::Calm, ""), false);
        assert_eq!(read(&path, 0.0).len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_read_matches_linear_across_chunks_and_rotation() {
        let dir = std::env::temp_dir().join(format!("rh-hist-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.jsonl");
        let rot = rotated(&path);
        let write_entries = |p: &Path, start: usize, end: usize| {
            let mut s = String::new();
            for i in start..end {
                let e = Entry {
                    t: i as f64 * 10.0,
                    level: Level::HeadsUp,
                    reasons: vec![EntryReason {
                        level: Level::HeadsUp,
                        key: format!("k{i:05}-padding-for-chunk-boundaries-xxxxxxxxxxxx"),
                        text: String::new(),
                    }],
                    acked: vec![],
                    session: false,
                };
                s.push_str(&serde_json::to_string(&e).unwrap());
                s.push('\n');
            }
            std::fs::write(p, s).unwrap();
        };
        write_entries(&rot, 0, 500);
        write_entries(&path, 500, 1200);
        let expected_cur: Vec<_> = read(&path, 0.0)
            .into_iter()
            .filter(|e| e.t >= 9000.0)
            .collect();
        assert_eq!(read(&path, 9000.0), expected_cur);
        let expected_both: Vec<_> = read(&path, 0.0)
            .into_iter()
            .filter(|e| e.t >= 4500.0)
            .collect();
        assert_eq!(read(&path, 4500.0), expected_both);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_survives_clock_step_back_in_current_and_rotated() {
        let dir = std::env::temp_dir().join(format!("rh-hist-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.jsonl");
        let rot = rotated(&path);
        let fmt_entry = |t: f64, i: usize| {
            let e = Entry {
                t,
                level: Level::HeadsUp,
                reasons: vec![EntryReason {
                    level: Level::HeadsUp,
                    key: format!("k{i:04}-padding-for-chunk-boundaries-xxxxxxxxxxxx"),
                    text: String::new(),
                }],
                acked: vec![],
                session: false,
            };
            let mut s = serde_json::to_string(&e).unwrap();
            s.push('\n');
            s
        };
        // Current file: in-range entries before and after 700 clock-behind lines.
        let mut cur = String::new();
        for i in 0..5 {
            cur.push_str(&fmt_entry(5000.0 + i as f64, i));
        }
        for i in 0..700 {
            cur.push_str(&fmt_entry(100.0 + i as f64 * 0.1, 10 + i));
        }
        for i in 0..5 {
            cur.push_str(&fmt_entry(6000.0 + i as f64, 800 + i));
        }
        std::fs::write(&path, cur).unwrap();

        // Rotated file: 100 in-range lines followed by one clock-behind last line.
        let mut r = String::new();
        for i in 0..100 {
            r.push_str(&fmt_entry(5000.0 + i as f64, 1000 + i));
        }
        r.push_str(&fmt_entry(100.0, 2000));
        std::fs::write(&rot, r).unwrap();

        let expected: Vec<_> = read(&path, 0.0)
            .into_iter()
            .filter(|e| e.t >= 4000.0)
            .collect();
        assert_eq!(expected.len(), 110);
        assert_eq!(read(&path, 4000.0), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_does_not_record_what_it_has_not_heard_yet() {
        let dir = std::env::temp_dir().join(format!("rh-hist-settle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.jsonl");
        let mut lit = Snapshot::default();
        lit.lamp.level = Level::HeadsUp;
        lit.lamp.reasons = vec![Reason {
            level: Level::HeadsUp,
            key: "remote:rime:fs:/".into(),
            ..Default::default()
        }];
        Recorder::at(path.clone()).record(&lit, false);
        // The new daemon starts calm: rime has not answered it yet.
        let mut r = Recorder::at(path.clone());
        r.record(&Snapshot::default(), true);
        r.record(&lit, true);
        assert_eq!(read(&path, 0.0).len(), 1);
        // One that is still calm once settled did change.
        let mut r = Recorder::at(path.clone());
        r.record(&Snapshot::default(), true);
        r.record(&Snapshot::default(), false);
        assert_eq!(read(&path, 0.0).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
