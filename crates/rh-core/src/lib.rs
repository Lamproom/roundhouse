//! Everything Roundhouse knows that is not drawing: where files live, the
//! config, the collectors, the lamp rules, the socket protocol and the
//! waybar reader.

pub mod ack;
pub mod background;
pub mod collect;
pub mod config;
pub mod history;
pub mod lamp;
pub mod model;
pub mod paths;
pub mod preflight;
pub mod protocol;
pub mod remote;
pub mod run;
pub mod security;
pub mod smart;
pub mod snapper;
pub mod storage_growth;
pub mod transport;
pub mod trend;
pub mod updates;
pub mod waybar;

pub use bar_anchor::{Anchor, Edge};

/// Formats a byte count the way `df -h` does: 1024-based, one decimal under 10.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "K", "M", "G", "T", "P"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", UNITS[i])
    } else {
        format!("{v:.0} {}", UNITS[i])
    }
}

/// Formats seconds as "3d 4h", "14h 39m", "12m" or "40s".
pub fn duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    let (d, h, m) = (s / 86_400, (s % 86_400) / 3600, (s % 3600) / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

/// "Nov 11 14:03" in local time.
#[cfg(unix)]
pub fn clock(t: f64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = t as libc::time_t;
    // SAFETY: an all-zero tm is valid, and localtime_r only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return format!("{t:.0}");
    }
    format!(
        "{} {:>2} {:02}:{:02}",
        MONTHS[tm.tm_mon.clamp(0, 11) as usize],
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

#[cfg(not(unix))]
pub fn clock(t: f64) -> String {
    format!("{t:.0}")
}

/// Parses "30m", "24h" or "7d" into seconds.
pub fn parse_span(s: &str) -> Option<f64> {
    let unit = s.chars().last()?;
    let n: f64 = s.strip_suffix(unit)?.parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let mult = match unit {
        's' => 1.0,
        'm' => 60.0,
        'h' => 3600.0,
        'd' => 86_400.0,
        _ => return None,
    };
    Some(n * mult)
}

use std::borrow::Cow;

fn has_escape_or_control(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c < 0x20 || c == 0x7f {
            return true;
        }
        if c == 0xc2 && b.get(i + 1).is_some_and(|n| (0x80..=0x9f).contains(n)) {
            return true;
        }
        i += 1;
    }
    false
}

fn write_printable(s: &str, out: &mut String) {
    let mut rest = s;
    while !rest.is_empty() {
        let b = rest.as_bytes();
        let mut clean = 0;
        while clean < b.len() {
            let c = b[clean];
            if c < 0x20 || c == 0x7f {
                break;
            }
            if c == 0xc2 && b.get(clean + 1).is_some_and(|n| (0x80..=0x9f).contains(n)) {
                break;
            }
            clean += 1;
        }
        if clean > 0 {
            out.push_str(&rest[..clean]);
            rest = &rest[clean..];
            continue;
        }
        let Some(c) = rest.chars().next() else {
            break;
        };
        if c == '\x1b' {
            rest = &rest[1..];
            if rest.starts_with('[') {
                rest = &rest[1..];
                while rest
                    .as_bytes()
                    .first()
                    .is_some_and(|b| (0x30..=0x3f).contains(b))
                {
                    rest = &rest[1..];
                }
                while rest
                    .as_bytes()
                    .first()
                    .is_some_and(|b| (0x20..=0x2f).contains(b))
                {
                    rest = &rest[1..];
                }
                if rest
                    .as_bytes()
                    .first()
                    .is_some_and(|b| (0x40..=0x7e).contains(b))
                {
                    rest = &rest[1..];
                }
            } else if rest.starts_with(']') {
                rest = &rest[1..];
                while let Some(ch) = rest.chars().next() {
                    if ch == '\x07' {
                        rest = &rest[1..];
                        break;
                    }
                    if rest.starts_with("\x1b\\") {
                        rest = &rest[2..];
                        break;
                    }
                    rest = &rest[ch.len_utf8()..];
                }
            }
            continue;
        }
        if c == '\u{9b}' {
            rest = &rest[c.len_utf8()..];
            while rest
                .as_bytes()
                .first()
                .is_some_and(|b| (0x30..=0x3f).contains(b))
            {
                rest = &rest[1..];
            }
            while rest
                .as_bytes()
                .first()
                .is_some_and(|b| (0x20..=0x2f).contains(b))
            {
                rest = &rest[1..];
            }
            if rest
                .as_bytes()
                .first()
                .is_some_and(|b| (0x40..=0x7e).contains(b))
            {
                rest = &rest[1..];
            }
            continue;
        }
        rest = &rest[c.len_utf8()..];
        if matches!(c, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
}

/// Strips terminal escape sequences (CSI/OSC) and replaces or drops control
/// characters, borrowing `s` directly when it is already clean.
pub fn printable_cow(s: &str) -> Cow<'_, str> {
    if !has_escape_or_control(s) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    write_printable(s, &mut out);
    Cow::Owned(out)
}

/// Writes sanitized `s` into `out` after clearing it, reusing `out`'s buffer.
pub fn printable_into(s: &str, out: &mut String) {
    out.clear();
    if !has_escape_or_control(s) {
        out.push_str(s);
    } else {
        write_printable(s, out);
    }
}

/// Strips terminal escape sequences (CSI/OSC) and replaces or drops control
/// characters so untrusted text (process names, mount points, remote peers)
/// cannot inject terminal controls or forge output lines.
pub fn printable(s: &str) -> String {
    printable_cow(s).into_owned()
}

/// Returns a slice of `s` truncated to at most `max` Unicode scalar values.
pub fn truncate_chars_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    match s.char_indices().nth(max) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Truncates `s` to at most `max` Unicode scalar values.
pub fn truncate_chars(s: &str, max: usize) -> String {
    truncate_chars_str(s, max).to_string()
}

/// Unix time in seconds.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_sizes() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(137 * 1024 * 1024 * 1024), "137 G");
        assert_eq!(human(6_600 * 1024 * 1024 * 1024), "6.4 T");
        assert_eq!(human(1536), "1.5 K");
    }

    #[test]
    fn spans() {
        assert_eq!(parse_span("24h"), Some(86_400.0));
        assert_eq!(parse_span("7d"), Some(604_800.0));
        assert_eq!(parse_span("30m"), Some(1800.0));
        assert_eq!(parse_span("x"), None);
        assert_eq!(parse_span(""), None);
        assert_eq!(parse_span("5é"), None);
        assert_eq!(parse_span("-5h"), None);
        assert_eq!(parse_span("infh"), None);
    }

    #[test]
    fn durations() {
        assert_eq!(duration(52_740.0), "14h 39m");
        assert_eq!(duration(3.0 * 86_400.0 + 4.0 * 3600.0), "3d 4h");
        assert_eq!(duration(720.0), "12m");
        assert_eq!(duration(40.0), "40s");
    }

    #[test]
    fn printable_strips_escapes_and_controls() {
        assert_eq!(
            printable("\x1b]0;PWNED\x07\x1b[31mdisk\x1b[0m\nlamp\tcalm"),
            "disk lamp calm"
        );
        assert_eq!(printable("\x1b]0;title\x1b\\\u{9b}1;31mhi\x7f\x00"), "hi");
        assert_eq!(
            printable("CPU is at 94°C (limit 95°C) · mostly plos-db"),
            "CPU is at 94°C (limit 95°C) · mostly plos-db"
        );
        assert_eq!(truncate_chars("94°C · ok", 4), "94°C");
        assert_eq!(truncate_chars("abc", 10), "abc");
    }
}
