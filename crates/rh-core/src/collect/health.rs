//! Damage the kernel already knows about: processes it killed for memory,
//! arrays that lost a disk, filesystems that logged errors. All of it is a
//! few small reads from `/proc` and `/sys`.

use super::{read, read_small, read_trim, ProcFile};
use crate::model::{ArrayHealth, Level};
use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long an OOM kill stays worth saying.
const OOM_FOR: Duration = Duration::from_secs(600);

/// `oom_kill` in `/proc/vmstat`: kills since boot, cgroup limits included.
pub fn parse_oom(vmstat: &str) -> Option<u64> {
    parse_oom_bytes(vmstat.as_bytes())
}

fn parse_oom_bytes(vmstat: &[u8]) -> Option<u64> {
    let start = if vmstat.starts_with(b"oom_kill ") {
        9
    } else {
        vmstat
            .windows(10)
            .position(|w| w == b"\noom_kill ")
            .map(|i| i + 10)?
    };
    let rest = &vmstat[start..];
    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    std::str::from_utf8(&rest[..end]).ok()?.trim().parse().ok()
}

/// Counts OOM kills since the daemon started, for ten minutes each.
#[derive(Debug, Default)]
pub struct Oom {
    file: ProcFile,
    buf: Vec<u8>,
    last: Option<u64>,
    recent: VecDeque<(Instant, u64)>,
    /// The kernel's own count, so it only starts over with the machine.
    total: u64,
}

impl Oom {
    /// Returns `(kills_in_last_10m, kills_since_boot)`.
    pub fn sample(&mut self) -> (u64, u64) {
        if self.file.read_into("/proc/vmstat", &mut self.buf) {
            if let Some(n) = parse_oom_bytes(&self.buf) {
                return self.add(n, Instant::now());
            }
        }
        (0, self.total)
    }

    fn add(&mut self, n: u64, now: Instant) -> (u64, u64) {
        if let Some(d) = self.last.replace(n).and_then(|p| n.checked_sub(p)) {
            if d > 0 {
                self.recent.push_back((now, d));
            }
        }
        self.total = n;
        while self
            .recent
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > OOM_FOR)
        {
            self.recent.pop_front();
        }
        (self.recent.iter().map(|(_, n)| n).sum(), self.total)
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// The sum of btrfs's per-device counters (`write_errs 0`).
pub fn parse_btrfs_errors(text: &str) -> u64 {
    text.lines()
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .sum()
}

fn zfs_rank(state: &str) -> u64 {
    match state {
        "DEGRADED" => 1,
        "FAULTED" => 2,
        "OFFLINE" | "REMOVED" => 3,
        "UNAVAIL" => 4,
        "SUSPENDED" => 5,
        _ => 2,
    }
}

/// Every md array, btrfs filesystem and ZFS pool that is not well.
pub fn arrays(sys: &Path, proc_: &Path) -> Vec<ArrayHealth> {
    let mut out = vec![];
    let mut bad = |key: String, level: Level, rank: u64, text: String| {
        out.push(ArrayHealth {
            key,
            level,
            rank,
            text,
        });
    };
    let mut buf = [0u8; 64];
    for md in names(&sys.join("block")) {
        if !md.starts_with("md") {
            continue;
        }
        let dir = sys.join("block").join(&md).join("md");
        if let Some(state) = read_small(dir.join("array_state"), &mut buf) {
            let state = state.trim();
            // A firmware RAID container (Intel IMSM, DDF) only holds the
            // metadata for the arrays inside it, and is always inactive.
            // Its members read `external:/md127/0` and still count.
            let container = state == "inactive"
                && read_trim(dir.join("metadata_version"))
                    .and_then(|v| {
                        v.strip_prefix("external:")
                            .map(|m| !m.starts_with(['/', '-']))
                    })
                    .unwrap_or(false);
            if container {
                continue;
            }
            if matches!(state, "broken" | "inactive") {
                bad(
                    format!("array:{md}"),
                    Level::Act,
                    u64::MAX,
                    format!("{md} is {state}"),
                );
                continue;
            }
        }
        let gone: u64 = read_small(dir.join("degraded"), &mut buf)
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        if gone > 0 {
            let disks = if gone == 1 { "disk" } else { "disks" };
            bad(
                format!("array:{md}"),
                Level::Act,
                gone,
                format!("{md} is degraded: {gone} {disks} missing"),
            );
        }
    }
    let btrfs = sys.join("fs/btrfs");
    for id in names(&btrfs) {
        let fs = btrfs.join(&id);
        let devinfo = fs.join("devinfo");
        if !devinfo.exists() {
            continue;
        }
        let (mut missing, mut errors) = (0u64, 0u64);
        for dev in names(&devinfo) {
            let dev = devinfo.join(dev);
            if read_small(dev.join("missing"), &mut buf).is_some_and(|s| s.trim() == "1") {
                missing += 1;
            }
            errors += read(dev.join("error_stats")).map_or(0, |t| parse_btrfs_errors(&t));
        }
        if missing > 0 || errors > 0 {
            let name = read_trim(fs.join("label"))
                .or_else(|| names(&fs.join("devices")).first().cloned())
                .unwrap_or_else(|| id.clone());
            if missing > 0 {
                let what = if missing == 1 {
                    "a device".to_string()
                } else {
                    format!("{missing} devices")
                };
                bad(
                    format!("array:{id}"),
                    Level::Act,
                    missing,
                    format!("btrfs {name} is missing {what}"),
                );
            } else {
                bad(
                    format!("array:{id}"),
                    Level::HeadsUp,
                    errors,
                    format!(
                        "btrfs {name} has logged {errors} device errors (`btrfs device stats` names them, -z clears them)"
                    ),
                );
            }
        }
    }
    let zfs = proc_.join("spl/kstat/zfs");
    for pool in names(&zfs) {
        if let Some(state) = read_small(zfs.join(&pool).join("state"), &mut buf) {
            let state = state.trim();
            if !state.is_empty() && state != "ONLINE" {
                bad(
                    format!("array:{pool}"),
                    Level::Act,
                    zfs_rank(state),
                    format!("ZFS pool {pool} is {state}"),
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oom_kills_are_news_for_a_while() {
        // From /proc/vmstat.
        assert_eq!(
            parse_oom("pgmajfault 12\noom_kill 3\ndrop_pagecache 0\n"),
            Some(3)
        );
        let mut o = Oom::default();
        let t = Instant::now();
        // Kills from before the daemon started are not, but they count
        // toward the rank, so a restarted daemon ranks the next one higher.
        assert_eq!(o.add(3, t), (0, 3));
        assert_eq!(o.add(5, t + Duration::from_secs(5)), (2, 5));
        assert_eq!(o.add(5, t + Duration::from_secs(500)), (2, 5));
        assert_eq!(o.add(7, t + Duration::from_secs(510)), (4, 7));
        assert_eq!(o.add(7, t + Duration::from_secs(700)), (2, 7));
    }

    #[test]
    fn finds_arrays_that_are_not_well() {
        let root = std::env::temp_dir().join(format!("rh-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let put = |p: &str, v: &str| {
            let p = root.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, v).unwrap();
        };
        let sick = || arrays(&root.join("sys"), &root.join("proc"));
        put("sys/block/md0/md/degraded", "0\n");
        put("sys/block/sda/size", "1\n");
        put("sys/fs/btrfs/features/skinny_metadata", "0\n");
        let dev = "sys/fs/btrfs/960c42d0/devinfo/1";
        put("sys/fs/btrfs/960c42d0/label", "data\n");
        put(&format!("{dev}/missing"), "0\n");
        let stats = |w: u32| {
            format!(
                "write_errs {w}\nread_errs 0\nflush_errs 0\ncorruption_errs 0\ngeneration_errs 0\n"
            )
        };
        put(&format!("{dev}/error_stats"), &stats(0));
        put("proc/spl/kstat/zfs/tank/state", "ONLINE\n");
        assert_eq!(sick(), []);
        put("sys/block/md0/md/degraded", "1\n");
        put(&format!("{dev}/error_stats"), &stats(4));
        put("proc/spl/kstat/zfs/tank/state", "DEGRADED\n");
        let s = sick();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].text, "md0 is degraded: 1 disk missing");
        assert!(s[1]
            .text
            .starts_with("btrfs data has logged 4 device errors"));
        assert_eq!((s[1].level, s[2].level), (Level::HeadsUp, Level::Act));
        assert_eq!(s[2].text, "ZFS pool tank is DEGRADED");
        put(&format!("{dev}/missing"), "1\n");
        assert_eq!(sick()[1].text, "btrfs data is missing a device");

        put("sys/block/md1/md/array_state", "broken\n");
        put("sys/block/md2/md/array_state", "inactive\n");
        put("proc/spl/kstat/zfs/tank/state", "SUSPENDED\n");
        // Intel firmware RAID: the container, and a member that stopped.
        put("sys/block/md127/md/array_state", "inactive\n");
        put("sys/block/md127/md/metadata_version", "external:imsm\n");
        put("sys/block/md126/md/array_state", "inactive\n");
        put("sys/block/md126/md/metadata_version", "external:/md127/0\n");
        let s = sick();
        assert!(!s.iter().any(|a| a.key == "array:md127"));
        assert!(s.iter().any(|a| a.key == "array:md126"));
        assert!(s
            .iter()
            .any(|a| a.key == "array:md1" && a.text == "md1 is broken" && a.level == Level::Act));
        assert!(s
            .iter()
            .any(|a| a.key == "array:md2" && a.text == "md2 is inactive" && a.level == Level::Act));
        let z = s.iter().find(|a| a.key == "array:tank").unwrap();
        assert!(z.rank > zfs_rank("DEGRADED"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
