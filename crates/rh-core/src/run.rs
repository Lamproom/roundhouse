//! Watched update runs: what `rh updates run` reads from its command's
//! output, when it calls a run waiting, and how a run is told. Pure; the
//! terminal and the processes are `rh`'s.

use crate::model::{RunState, UpdateRun};

/// Quiet this long, with nothing busy, at a line that asks something: the
/// run waits on you.
pub const WAIT_AFTER: f64 = 15.0;

/// Seconds the command's processes must have used no CPU.
pub const IDLE_FOR: f64 = 10.0;

/// The longest question kept.
const ASKS_MAX: usize = 200;

/// Reads a command's output as it streams: the step it is on (topgrade's
/// "―― 14:12:51 - System update ――" headings), the steps its summary says
/// failed, and the line it has not ended yet, which is where a prompt sits.
#[derive(Debug, Default, Clone)]
pub struct Transcript {
    /// The unfinished line, raw.
    partial: Vec<u8>,
    /// True right after `\r`: a following `\n` ends the line, while other
    /// bytes overwrite it like a progress bar.
    cr: bool,
    /// The last finished line with something on it.
    last_line: String,
    pub step: String,
    pub failed: Vec<String>,
    pub after_summary: Vec<String>,
    in_summary: bool,
    saw_summary: bool,
}

impl Transcript {
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            match b {
                b'\n' => {
                    self.cr = false;
                    let partial = std::mem::take(&mut self.partial);
                    let lossy = String::from_utf8_lossy(&partial);
                    self.line(&lossy);
                    self.partial = partial;
                    self.partial.clear();
                    i += 1;
                }
                // Defer clearing so `\r\n` (pty ONLCR) finishes the line.
                b'\r' => {
                    self.cr = true;
                    i += 1;
                }
                _ => {
                    if self.cr {
                        self.partial.clear();
                        self.cr = false;
                    }
                    let rest = &bytes[i..];
                    let span = rest
                        .iter()
                        .position(|&c| c == b'\n' || c == b'\r')
                        .unwrap_or(rest.len());
                    let room = 4096usize.saturating_sub(self.partial.len());
                    if room > 0 {
                        self.partial.extend_from_slice(&rest[..span.min(room)]);
                    }
                    i += span;
                }
            }
        }
    }

    fn line(&mut self, raw: &str) {
        let line = crate::printable_cow(raw);
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        self.last_line.clear();
        self.last_line
            .push_str(crate::truncate_chars_str(line, ASKS_MAX));
        if let Some(step) = heading(line) {
            if step == "Summary" {
                self.in_summary = true;
                self.saw_summary = true;
            } else {
                self.in_summary = false;
                if self.saw_summary && !self.after_summary.iter().any(|s| s == step) {
                    self.after_summary.push(step.to_string());
                }
                self.step.clear();
                self.step.push_str(step);
            }
            return;
        }
        if self.in_summary {
            if let Some((name, result)) = line.rsplit_once(": ") {
                if result.starts_with("FAILED") && !self.failed.iter().any(|f| f == name) {
                    self.failed.push(name.to_string());
                }
            }
        }
    }

    /// The unfinished line, as text: a prompt waits at the end of one.
    pub fn tail(&self) -> String {
        if self.partial.is_empty() {
            return String::new();
        }
        let lossy = String::from_utf8_lossy(&self.partial);
        let t = crate::printable_cow(&lossy);
        crate::truncate_chars_str(t.trim(), ASKS_MAX).to_owned()
    }

    /// True if there is any non-whitespace unfinished content (fast check
    /// without allocating).
    pub fn has_tail(&self) -> bool {
        if self.partial.is_empty() {
            return false;
        }
        let lossy = String::from_utf8_lossy(&self.partial);
        !crate::printable_cow(&lossy).trim().is_empty()
    }

    /// What it asks: the unfinished line, else the last line it printed.
    pub fn asks(&self) -> String {
        let t = self.tail();
        if t.is_empty() {
            self.last_line.clone()
        } else {
            t
        }
    }
}

/// A topgrade step heading: a rule, a time, " - " and the step's name.
pub fn heading(line: &str) -> Option<&str> {
    let is_rule = |c: char| matches!(c, '―' | '─' | '━' | '—');
    let rest = line.trim_start();
    let body = rest.trim_start_matches(is_rule);
    if body.len() == rest.len() {
        return None;
    }
    let body = body.trim_start();
    let (time, name) = body.split_once(" - ")?;
    let tb = time.as_bytes();
    if tb.len() != 8
        || tb[2] != b':'
        || tb[5] != b':'
        || !tb[0].is_ascii_digit()
        || !tb[1].is_ascii_digit()
        || !tb[3].is_ascii_digit()
        || !tb[4].is_ascii_digit()
        || !tb[6].is_ascii_digit()
        || !tb[7].is_ascii_digit()
    {
        return None;
    }
    let name = name.trim_end_matches(is_rule).trim();
    (!name.is_empty()).then_some(name)
}

/// The run waits on you when it has printed nothing for `WAIT_AFTER`, its
/// processes used no CPU for `IDLE_FOR`, and it either stopped mid-line (a
/// prompt) or one of its processes reads the terminal.
pub fn waiting(quiet: f64, idle: f64, tail: &str, reads_tty: bool) -> bool {
    quiet >= WAIT_AFTER && idle >= IDLE_FOR && (!tail.is_empty() || reads_tty)
}

impl UpdateRun {
    /// How this run stands, in a line: "Waiting on you for 4m: Proceed? [Y/n]".
    pub fn text(&self, now: f64) -> String {
        let d = crate::duration;
        let took = |end: f64| d(end - self.began.max(self.asked));
        match self.state {
            RunState::Queued if self.after.contains(':') => {
                format!("Starts at {}.", self.after)
            }
            RunState::Queued if self.after.is_empty() => "Queued to start.".into(),
            RunState::Queued => format!("Starts when {} finishes.", self.after),
            RunState::Running if self.step.is_empty() => {
                format!("Updating for {}.", took(now))
            }
            RunState::Running => format!("Updating for {}: {}.", took(now), self.step),
            RunState::Waiting => {
                let mut s = format!("Waiting on you for {}", d(now - self.waiting_since));
                if !self.asks.is_empty() {
                    s.push_str(&format!(": {}", self.asks));
                }
                s
            }
            RunState::Finished => format!(
                "Finished {} ago, took {}.",
                d(now - self.ended),
                took(self.ended)
            ),
            RunState::Failed => {
                let what = if !self.failed.is_empty() {
                    format!(" in {}", self.failed.join(", "))
                } else if self.after_summary.len() > 1 {
                    format!(" after the summary ({})", self.after_summary.join(" or "))
                } else if let Some(only) = self.after_summary.first() {
                    format!(" at {only}")
                } else if !self.step.is_empty() {
                    format!(" at {}", self.step)
                } else {
                    String::new()
                };
                format!(
                    "Failed{what} {} ago, after {}.",
                    d(now - self.ended),
                    took(self.ended)
                )
            }
            RunState::Stopped => {
                let at = if self.step.is_empty() {
                    String::new()
                } else {
                    format!(" at {}", self.step)
                };
                format!(
                    "Stopped{at} {} ago: its window closed.",
                    d(now - self.ended)
                )
            }
        }
    }

    /// The short form for a row: "waiting 4m", "failed 2h ago".
    pub fn brief(&self, now: f64) -> String {
        let d = crate::duration;
        match self.state {
            RunState::Queued => "queued".into(),
            RunState::Running => format!("running {}", d(now - self.began.max(self.asked))),
            RunState::Waiting => format!("waiting {}", d(now - self.waiting_since)),
            RunState::Finished => format!("finished {} ago", d(now - self.ended)),
            RunState::Failed => format!("failed {} ago", d(now - self.ended)),
            RunState::Stopped => format!("stopped {} ago", d(now - self.ended)),
        }
    }
}

/// "03:00" or "3:00" as (hour, minute).
pub fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60 && s.trim().len() <= 5).then_some((h, m))
}

/// The next time the local clock reads `hh:mm`, after `now`.
#[cfg(unix)]
pub fn next_at(now: f64, hh: u32, mm: u32) -> f64 {
    let secs = now as libc::time_t;
    // SAFETY: an all-zero tm is valid; localtime_r and mktime only use it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return now;
    }
    tm.tm_hour = hh as i32;
    tm.tm_min = mm as i32;
    tm.tm_sec = 0;
    tm.tm_isdst = -1;
    let mut t = unsafe { libc::mktime(&mut tm) } as f64;
    if t <= now {
        tm.tm_mday += 1;
        tm.tm_isdst = -1;
        t = unsafe { libc::mktime(&mut tm) } as f64;
    }
    t
}

#[cfg(not(unix))]
pub fn next_at(now: f64, _: u32, _: u32) -> f64 {
    now
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_name_the_step() {
        assert_eq!(
            heading("―― 14:12:51 - System update ――――――――――――――"),
            Some("System update")
        );
        assert_eq!(
            heading("── 09:01:02 - Git repositories ──"),
            Some("Git repositories")
        );
        assert_eq!(heading("System update: OK"), None);
        assert_eq!(heading("―――――――――"), None);
        assert_eq!(heading("―― soon - nope ――"), None);
    }

    #[test]
    fn the_transcript_follows_steps_and_the_summary() {
        let mut t = Transcript::default();
        t.feed(b"\x1b[1m\xe2\x80\x95\xe2\x80\x95 14:12:51 - System update \xe2\x80\x95\xe2\x80\x95\x1b[0m\n");
        assert_eq!(t.step, "System update");
        t.feed(b"downloading 10%\rdownloading 100%\n");
        t.feed(b":: Proceed with installation? [Y/n] ");
        assert_eq!(t.tail(), ":: Proceed with installation? [Y/n]");
        assert_eq!(t.asks(), ":: Proceed with installation? [Y/n]");
        t.feed(b"y\n");
        assert_eq!(t.tail(), "");
        assert_eq!(t.asks(), ":: Proceed with installation? [Y/n] y");
        t.feed("―― 14:20:00 - Rust ――\nerror: no network\n".as_bytes());
        t.feed("―― 14:21:00 - Summary ――\nSystem update: OK\nRust: \x1b[31mFAILED\x1b[0m\nFlatpak: SKIPPED: not installed\n".as_bytes());
        assert_eq!(t.step, "Rust");
        assert_eq!(t.failed, ["Rust"]);
    }

    #[test]
    fn post_summary_steps_are_named_on_failure() {
        let mut t = Transcript::default();
        t.feed("―― 14:12:51 - System update ――\n".as_bytes());
        t.feed("―― 14:13:00 - Summary ――\nSystem update: OK\n".as_bytes());
        t.feed("―― 14:13:01 - Remove orphans ――\n".as_bytes());
        assert_eq!(t.after_summary, ["Remove orphans"]);
        let mut r = UpdateRun {
            state: RunState::Failed,
            asked: 100.0,
            began: 100.0,
            ended: 200.0,
            step: t.step.clone(),
            after_summary: t.after_summary.clone(),
            ..Default::default()
        };
        assert_eq!(r.text(260.0), "Failed at Remove orphans 1m ago, after 1m.");
        t.feed("―― 14:13:02 - Restart gantry ――\n".as_bytes());
        assert_eq!(t.after_summary, ["Remove orphans", "Restart gantry"]);
        r.step = t.step.clone();
        r.after_summary = t.after_summary.clone();
        assert_eq!(
            r.text(260.0),
            "Failed after the summary (Remove orphans or Restart gantry) 1m ago, after 1m."
        );
    }

    #[test]
    fn the_transcript_handles_pty_crlf_and_split_endings() {
        let mut t = Transcript::default();
        t.feed(b"\x1b[1m\xe2\x80\x95\xe2\x80\x95 14:12:51 - System update \xe2\x80\x95\xe2\x80\x95\x1b[0m\r\n");
        assert_eq!(t.step, "System update");
        t.feed(b"downloading 10%\rdownloading 100%\r");
        t.feed(b"\n");
        assert_eq!(t.asks(), "downloading 100%");
        t.feed(b":: Proceed? [Y/n] ");
        assert_eq!(t.tail(), ":: Proceed? [Y/n]");
        t.feed(b"y\r\n");
        assert_eq!(t.tail(), "");
        t.feed("── 14:13:00 - Rust ──\r\n".as_bytes());
        t.feed(
            "── 14:13:01 - Summary ──\r\nSystem update: OK\r\nRust: \x1b[31mFAILED\x1b[0m\r\n"
                .as_bytes(),
        );
        assert_eq!(t.step, "Rust");
        assert_eq!(t.failed, ["Rust"]);
    }

    #[test]
    fn waiting_needs_quiet_idle_and_a_question() {
        assert!(waiting(20.0, 12.0, "Continue? (Y)es/(N)o", false));
        assert!(waiting(20.0, 12.0, "", true));
        // A silent build still uses CPU.
        assert!(!waiting(60.0, 0.0, "Continue?", true));
        // A finished line and nobody reading: a slow download, say.
        assert!(!waiting(60.0, 60.0, "", false));
        assert!(!waiting(5.0, 60.0, "Continue?", true));
    }

    #[test]
    fn a_run_says_how_it_stands() {
        let now = 10_000.0;
        let mut r = UpdateRun {
            state: RunState::Waiting,
            asked: now - 900.0,
            began: now - 600.0,
            waiting_since: now - 240.0,
            asks: "Proceed with installation? [Y/n]".into(),
            step: "System update".into(),
            ..Default::default()
        };
        assert_eq!(
            r.text(now),
            "Waiting on you for 4m: Proceed with installation? [Y/n]"
        );
        assert_eq!(r.brief(now), "waiting 4m");
        r.state = RunState::Running;
        assert_eq!(r.text(now), "Updating for 10m: System update.");
        r.state = RunState::Failed;
        r.ended = now - 7200.0;
        r.began = r.ended - 1740.0;
        r.asked = r.began;
        r.failed = vec!["Rust".into()];
        assert_eq!(r.text(now), "Failed in Rust 2h 0m ago, after 29m.");
        r.state = RunState::Finished;
        assert_eq!(r.text(now), "Finished 2h 0m ago, took 29m.");
        r.state = RunState::Queued;
        r.after = "Picture Disc".into();
        assert_eq!(r.text(now), "Starts when Picture Disc finishes.");
        r.after = "03:00".into();
        assert_eq!(r.text(now), "Starts at 03:00.");
    }

    #[test]
    fn times_of_day() {
        assert_eq!(parse_hhmm("03:00"), Some((3, 0)));
        assert_eq!(parse_hhmm("23:59"), Some((23, 59)));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("3"), None);
        let now = 1_797_000_000.0;
        let t = next_at(now, 3, 0);
        assert!(t > now && t <= now + 86_400.0 + 3600.0);
    }

    #[test]
    fn states_from_a_newer_runner_read_as_running() {
        let r: UpdateRun = serde_json::from_str(r#"{"state":"pondering"}"#).unwrap();
        assert_eq!(r.state, RunState::Running);
        assert!(r.state.live());
        assert!(!RunState::Stopped.live());
    }
}
