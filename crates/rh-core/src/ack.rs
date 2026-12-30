//! Acknowledged reasons: "I know, stop telling me". An acknowledged reason
//! stays listed, dimmed, and no longer lights the lamp.
//!
//! An acknowledgement ends when its condition clears or gets worse, so it can
//! never hide a new problem. One with a time limit (`rh ack KEY --for 7d`)
//! outlives the condition clearing, for things that come and go.

use crate::model::{Lamp, Level, Reason, Snapshot};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

/// How long after a start an acknowledged condition may take to show up
/// again (shares, other machines) before it counts as having cleared while
/// nobody was watching.
const SETTLE: f64 = 600.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Ack {
    /// The reason's key.
    pub key: String,
    /// The level it was acknowledged at; a higher one lights the lamp again.
    pub level: Level,
    /// Severity rank within `level`; a higher rank lights the lamp again.
    #[serde(default)]
    pub rank: u64,
    /// Unix seconds.
    pub at: f64,
    /// When it ends by itself, if it does.
    #[serde(default)]
    pub until: Option<f64>,
    /// Monotonic deadline used within this daemon process so wall-clock steps
    /// cannot expire timed acknowledgements early or hold them forever.
    #[serde(skip)]
    pub mono_until: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct Acks {
    list: Vec<Ack>,
    /// Keys seen lit since the start, so a condition that is gone is told
    /// from one that has not been sampled yet.
    seen: HashSet<String>,
    started: Option<f64>,
}

/// Keys or key prefixes whose underlying source could not be read in this
/// snapshot, so existing acknowledgements are kept instead of dropped.
pub fn unreadable_prefixes(s: &Snapshot) -> Vec<String> {
    let mut out = Vec::new();
    for h in &s.remotes {
        if !h.online || h.stale || h.blind {
            out.push(format!("{}{}:", crate::lamp::REMOTE_KEY, h.name));
        }
        if h.unseen {
            out.push(format!("{}{}", crate::lamp::REMOTE_KEY, h.name));
        }
    }
    if s.machine.drives.is_empty() {
        out.push("drive:".into());
    }
    for d in &s.disks {
        for fs in &d.filesystems {
            if fs.stale {
                let mount = fs.mounts.first().map(String::as_str).unwrap_or(&fs.source);
                out.push(format!("fs:{mount}"));
                out.push(format!("inodes:{mount}"));
            }
        }
    }
    if s.machine.health.units_system_stale {
        out.push("unit:system:".into());
    }
    if s.machine.health.units_user_stale {
        out.push("unit:user:".into());
    }
    if s.disks.is_empty() {
        for p in ["fs:", "inodes:", "ro:"] {
            out.push(p.into());
        }
    }
    out
}

fn is_unreadable(key: &str, unreadable: &[String]) -> bool {
    unreadable.iter().any(|p| {
        if p.ends_with(':') {
            key.starts_with(p)
        } else {
            key == p
        }
    })
}

fn is_unreadable_in_snapshot(key: &str, s: &Snapshot) -> bool {
    if let Some(rest) = key.strip_prefix(crate::lamp::REMOTE_KEY) {
        return s.remotes.iter().any(|h| {
            (!h.online || h.stale || h.blind)
                && rest
                    .strip_prefix(h.name.as_str())
                    .is_some_and(|r| r.starts_with(':') || (h.unseen && r.is_empty()))
        });
    }
    if s.disks.is_empty()
        && (key.starts_with("fs:") || key.starts_with("inodes:") || key.starts_with("ro:"))
    {
        return true;
    }
    if key.starts_with("drive:") && s.machine.drives.is_empty() {
        return true;
    }
    if let Some(mount) = key
        .strip_prefix("fs:")
        .or_else(|| key.strip_prefix("inodes:"))
    {
        return s.disks.iter().any(|d| {
            d.filesystems.iter().any(|fs| {
                fs.stale && fs.mounts.first().map(String::as_str).unwrap_or(&fs.source) == mount
            })
        });
    }
    if s.machine.health.units_system_stale && key.starts_with("unit:system:") {
        return true;
    }
    if s.machine.health.units_user_stale && key.starts_with("unit:user:") {
        return true;
    }
    false
}

impl Acks {
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Reads the acknowledgements kept from before a restart.
    pub fn load(path: &Path) -> Acks {
        Acks {
            list: std::fs::read_to_string(path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    /// Drops acknowledgements ranked by a count that starts over with the
    /// machine (`mem.oom`) when they are from before it did: the old, higher
    /// count would hide new kills. `booted` is Unix seconds.
    pub fn forget_counts_from_before(&mut self, booted: f64) {
        self.list.retain(|a| a.key != "mem.oom" || a.at >= booted);
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if self.list.is_empty() {
            return match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            };
        }
        let json = serde_json::to_string(&self.list).map_err(std::io::Error::other)?;
        crate::paths::write_private(path, json.as_bytes())
    }

    /// Acknowledges a reason that is lit, for `secs` or until it clears or
    /// gets worse.
    pub fn add(&mut self, reason: &Reason, wall: f64, mono: f64, secs: Option<f64>) {
        self.remove(&reason.key);
        self.seen.insert(reason.key.clone());
        self.list.push(Ack {
            key: reason.key.clone(),
            level: reason.level,
            rank: reason.rank,
            at: wall,
            until: secs.map(|s| wall + s),
            mono_until: secs.map(|s| mono + s),
        });
    }

    /// Whether there was one to take back.
    pub fn remove(&mut self, key: &str) -> bool {
        let n = self.list.len();
        self.list.retain(|a| a.key != key);
        self.list.len() < n
    }

    /// Like [`Acks::apply`], checking unreadable sources lazily against `snap`
    /// with zero heap allocations.
    pub fn apply_with_snapshot(
        &mut self,
        lamp: &mut Lamp,
        wall: f64,
        mono: f64,
        snap: &Snapshot,
    ) -> bool {
        self.apply_inner(lamp, wall, mono, |k| is_unreadable_in_snapshot(k, snap))
    }

    /// Ends what is over and moves the rest's reasons from `reasons` to
    /// `acked`. True when an acknowledgement ended.
    pub fn apply(&mut self, lamp: &mut Lamp, wall: f64, mono: f64, unreadable: &[String]) -> bool {
        self.apply_inner(lamp, wall, mono, |k| is_unreadable(k, unreadable))
    }

    fn apply_inner(
        &mut self,
        lamp: &mut Lamp,
        wall: f64,
        mono: f64,
        unreadable: impl Fn(&str) -> bool,
    ) -> bool {
        let started = *self.started.get_or_insert(mono);
        if self.list.is_empty() && lamp.acked.is_empty() {
            return false;
        }
        let had_acked = !lamp.acked.is_empty();
        let mut lit = std::mem::take(&mut lamp.reasons);
        if had_acked {
            lit.append(&mut lamp.acked);
        }
        let n = self.list.len();
        let seen = &mut self.seen;
        for a in &mut self.list {
            if a.mono_until.is_none() {
                if let Some(u) = a.until {
                    a.mono_until = Some(mono + (u - wall));
                }
            }
        }
        self.list.retain(|a| {
            if a.mono_until.is_some_and(|t| mono >= t) {
                return false;
            }
            match lit.iter().find(|r| r.key == a.key) {
                Some(r) => {
                    if !seen.contains(&a.key) {
                        seen.insert(a.key.clone());
                    }
                    (r.level, r.rank) <= (a.level, a.rank)
                }
                None => {
                    a.until.is_some()
                        || unreadable(&a.key)
                        || (!seen.contains(&a.key) && mono - started < SETTLE)
                }
            }
        });
        if self.list.len() < n {
            seen.retain(|k| self.list.iter().any(|a| a.key == *k));
        }
        if self.list.is_empty() {
            if had_acked {
                lit.sort_by_key(|r| std::cmp::Reverse(r.level));
            }
            lamp.level = lit.iter().map(|r| r.level).max().unwrap_or_default();
            lamp.reasons = lit;
            lamp.acked.clear();
            return self.list.len() < n;
        }
        let (mut acked, mut reasons): (Vec<_>, Vec<_>) = lit
            .into_iter()
            .partition(|r| self.list.iter().any(|a| a.key == r.key));
        if had_acked {
            for v in [&mut acked, &mut reasons] {
                v.sort_by_key(|r| std::cmp::Reverse(r.level));
            }
        }
        lamp.level = reasons.iter().map(|r| r.level).max().unwrap_or_default();
        lamp.reasons = reasons;
        lamp.acked = acked;
        self.list.len() < n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lamp(of: &[(&str, Level)]) -> Lamp {
        let reasons: Vec<Reason> = of
            .iter()
            .map(|(k, l)| Reason {
                level: *l,
                text: format!("{k} text"),
                tab: "storage".into(),
                key: (*k).into(),
                ..Default::default()
            })
            .collect();
        Lamp {
            level: reasons.iter().map(|r| r.level).max().unwrap_or_default(),
            reasons,
            ..Default::default()
        }
    }

    const DISK: (&str, Level) = ("fs:/data", Level::HeadsUp);

    #[test]
    fn an_acknowledged_reason_stops_lighting_the_lamp() {
        let mut a = Acks::default();
        let mut l = lamp(&[DISK, ("cpu.temp", Level::HeadsUp)]);
        a.add(&l.reasons[0], 0.0, 0.0, None);
        a.apply(&mut l, 0.0, 0.0, &[]);
        assert_eq!(l.reasons.len(), 1);
        assert_eq!(l.reasons[0].key, "cpu.temp");
        assert_eq!(l.acked[0].key, "fs:/data");
        let mut l = lamp(&[DISK]);
        a.apply(&mut l, 5.0, 5.0, &[]);
        assert_eq!(l.level, Level::Calm);
        // Taking it back lights it again.
        assert!(a.remove("fs:/data"));
        a.apply(&mut l, 6.0, 6.0, &[]);
        assert_eq!(l.level, Level::HeadsUp);
        assert!(l.acked.is_empty());
    }

    #[test]
    fn it_ends_when_the_condition_gets_worse() {
        let mut a = Acks::default();
        a.add(&lamp(&[DISK]).reasons[0], 0.0, 0.0, Some(1e6));
        let mut l = lamp(&[("fs:/data", Level::Act)]);
        assert!(a.apply(&mut l, 5.0, 5.0, &[]));
        assert_eq!(l.level, Level::Act);
        // And stays ended when it is back where it was.
        let mut l = lamp(&[DISK]);
        a.apply(&mut l, 10.0, 10.0, &[]);
        assert_eq!(l.level, Level::HeadsUp);
    }

    #[test]
    fn it_ends_when_rank_rises_within_the_same_level() {
        let mut a = Acks::default();
        let mut l1 = lamp(&[("array:md0", Level::Act)]);
        l1.reasons[0].rank = 1;
        a.add(&l1.reasons[0], 0.0, 0.0, None);
        a.apply(&mut l1, 0.0, 0.0, &[]);
        assert_eq!(l1.level, Level::Calm);

        // Second disk missing: same Level::Act, higher rank -> relights.
        let mut l2 = lamp(&[("array:md0", Level::Act)]);
        l2.reasons[0].rank = 2;
        assert!(a.apply(&mut l2, 5.0, 5.0, &[]));
        assert_eq!(l2.level, Level::Act);
        assert_eq!(l2.reasons.len(), 1);
    }

    #[test]
    fn it_ends_when_the_condition_clears() {
        let mut a = Acks::default();
        a.add(&lamp(&[DISK]).reasons[0], 0.0, 0.0, None);
        assert!(a.apply(&mut lamp(&[]), 5.0, 5.0, &[]));
        let mut l = lamp(&[DISK]);
        a.apply(&mut l, 10.0, 10.0, &[]);
        assert_eq!(l.level, Level::HeadsUp);
    }

    #[test]
    fn unreadable_source_keeps_acknowledgement_past_settle() {
        let mut a = Acks::default();
        let remote = ("remote:rime:fs:/mnt/tank", Level::Act);
        let l0 = lamp(&[remote, ("fs:/data", Level::HeadsUp)]);
        a.add(&l0.reasons[0], 0.0, 0.0, None);
        a.add(&l0.reasons[1], 0.0, 0.0, None);
        a.apply(&mut l0.clone(), 0.0, 0.0, &[]);

        // Remote goes asleep (`remote:rime:` unreadable) and `/` goes stale (`fs:/`).
        // Neither drops `remote:rime:fs:/mnt/tank`, while `fs:/data` clears!
        let mut snap = Snapshot::default();
        snap.remotes.push(crate::model::RemoteHost {
            name: "rime".into(),
            online: false,
            sleeps: true,
            ..Default::default()
        });
        snap.disks.push(crate::model::Disk {
            name: "sda".into(),
            filesystems: vec![crate::model::Filesystem {
                mounts: vec!["/".into()],
                stale: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        let prefixes = unreadable_prefixes(&snap);
        assert!(a.apply(&mut lamp(&[]), 5.0, 5.0, &prefixes));
        // Only `fs:/data` cleared; `remote:rime:fs:/mnt/tank` stays acked past SETTLE.
        assert!(!a.apply(&mut lamp(&[]), 1000.0, 1000.0, &prefixes));
        let mut back = lamp(&[remote]);
        a.apply(&mut back, 1005.0, 1005.0, &[]);
        assert_eq!(back.level, Level::Calm);
        assert_eq!(back.acked.len(), 1);
    }

    #[test]
    fn one_with_a_time_limit_outlives_the_condition() {
        let mut a = Acks::default();
        a.add(&lamp(&[DISK]).reasons[0], 1000.0, 0.0, Some(3600.0));
        assert!(!a.apply(&mut lamp(&[]), 1005.0, 5.0, &[]));
        let mut l = lamp(&[DISK]);
        // Wall clock jumps forward past 4600 while monotonic is still 3599 -> still acked.
        a.apply(&mut l, 9999.0, 3599.0, &[]);
        assert_eq!(l.level, Level::Calm);
        assert!(a.apply(&mut lamp(&[DISK]), 9999.0, 3600.0, &[]));
    }

    #[test]
    fn it_survives_a_restart_and_reports_save_errors() {
        let dir = std::env::temp_dir().join(format!("rh-acks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("acks.json");
        let mut a = Acks::default();
        a.add(&lamp(&[DISK]).reasons[0], 0.0, 0.0, None);
        a.save(&path).unwrap();
        // The share takes a while to be sampled; the acknowledgement waits.
        let mut b = Acks::load(&path);
        assert!(!b.apply(&mut lamp(&[]), 100.0, 100.0, &[]));
        let mut l = lamp(&[DISK]);
        b.apply(&mut l, 160.0, 160.0, &[]);
        assert_eq!(l.level, Level::Calm);
        // One whose condition cleared meanwhile does not wait forever.
        let mut c = Acks::load(&path);
        c.apply(&mut lamp(&[]), 100.0, 100.0, &[]);
        assert!(c.apply(&mut lamp(&[]), 100.0 + SETTLE, 100.0 + SETTLE, &[]));
        c.save(&path).unwrap();
        assert!(!path.exists());

        // Replacing acks.json with a directory makes save fail cleanly.
        std::fs::create_dir_all(&path).unwrap();
        assert!(a.save(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_host_with_colon_keeps_ack_while_offline() {
        let mut s = Snapshot::default();
        s.remotes.push(crate::model::RemoteHost {
            name: "box:9000".into(),
            online: false,
            ..Default::default()
        });
        assert!(is_unreadable_in_snapshot("remote:box:9000:disk:/", &s));
        assert!(!is_unreadable_in_snapshot("remote:box:9000", &s));
        assert!(!is_unreadable_in_snapshot("remote:other:disk:/", &s));
    }

    #[test]
    fn a_count_from_before_a_reboot_does_not_hide_new_kills() {
        let oom = |rank| Reason {
            key: "mem.oom".into(),
            level: Level::HeadsUp,
            rank,
            ..Default::default()
        };
        let mut a = Acks::default();
        a.add(&oom(40), 1000.0, 0.0, None);
        a.add(&lamp(&[DISK]).reasons[0], 1000.0, 0.0, None);
        a.forget_counts_from_before(900.0);
        assert_eq!(a.list.len(), 2);
        a.forget_counts_from_before(2000.0);
        let mut l = lamp(&[DISK]);
        l.reasons.push(oom(1));
        a.apply(&mut l, 2005.0, 5.0, &[]);
        assert_eq!(l.reasons, [oom(1)]);
        assert_eq!(l.acked.len(), 1);
    }
}
