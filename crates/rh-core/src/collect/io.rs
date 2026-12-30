//! Per-cgroup and Switchyard I/O write attribution.
//!
//! Reads `/sys/fs/cgroup<path>/io.stat` when the cgroup delegates the `io`
//! controller, and falls back to summing `/proc/<pid>/io` per `(pid, start_time)`
//! otherwise (common on systemd desktop sessions where `user@UID.service` does
//! not delegate `io`). Persists rolling 7-day hourly write totals per app in
//! `$ROUNDHOUSE_STATE_DIR/io-totals.json`.

use super::apps::ProcTable;
#[cfg(target_os = "linux")]
use super::apps::{self, Group};
use crate::model::IoApp;
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
#[cfg(target_os = "linux")]
use std::time::Instant;

const KEEP_HOURS: u64 = 7 * 24;
const DAY_HOURS: u64 = 24;
const MAX_APPS_SAVED: usize = 64;
const PRUNE_AT_APPS: usize = 96;
#[cfg(target_os = "linux")]
const MAX_APPS_EMITTED: usize = 24;
#[cfg(target_os = "linux")]
const SMOOTH_SECS: f64 = 5.0;
#[cfg(target_os = "linux")]
const RESET_GAP_SECS: f64 = 120.0;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct AppBuckets {
    detail: String,
    /// `(hour_epoch, bytes_written)` sorted ascending.
    hours: VecDeque<(u64, u64)>,
}

/// Rolling 7-day hourly write totals per app (`io-totals.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IoHistory {
    apps: BTreeMap<String, AppBuckets>,
}

impl IoHistory {
    pub fn load(path: &Path, now: f64) -> IoHistory {
        let mut h: IoHistory = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        h.prune(now);
        h
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        crate::paths::write_private_with(path, |f| {
            let mut w = std::io::BufWriter::with_capacity(32 * 1024, f);
            serde_json::to_writer(&mut w, self).map_err(std::io::Error::other)?;
            std::io::Write::flush(&mut w)
        })
    }

    pub fn add(&mut self, name: &str, detail: &str, delta_bytes: u64, now: f64) {
        if name.is_empty() || delta_bytes == 0 || now <= 0.0 {
            return;
        }
        let hour = (now.floor() as u64) / 3600;
        let min_hour = hour.saturating_sub(KEEP_HOURS);
        let entry = self
            .apps
            .entry(name.to_string())
            .or_insert_with(|| AppBuckets {
                detail: detail.to_string(),
                hours: VecDeque::new(),
            });
        if !detail.is_empty() {
            entry.detail = detail.to_string();
        }
        while entry.hours.front().is_some_and(|(h, _)| *h < min_hour) {
            entry.hours.pop_front();
        }
        match entry.hours.back_mut() {
            Some((h, bytes)) if *h == hour => *bytes = bytes.saturating_add(delta_bytes),
            _ => entry.hours.push_back((hour, delta_bytes)),
        }
        if self.apps.len() > PRUNE_AT_APPS {
            self.prune(now);
        }
    }

    pub fn totals(&self, name: &str, now: f64) -> (u64, u64) {
        let Some(entry) = self.apps.get(name) else {
            return (0, 0);
        };
        let hour = (now.max(0.0).floor() as u64) / 3600;
        let min_24 = hour.saturating_sub(DAY_HOURS.saturating_sub(1));
        let min_7d = hour.saturating_sub(KEEP_HOURS.saturating_sub(1));
        let mut d24 = 0u64;
        let mut d7 = 0u64;
        for &(h, b) in &entry.hours {
            if h >= min_7d {
                d7 = d7.saturating_add(b);
            }
            if h >= min_24 {
                d24 = d24.saturating_add(b);
            }
        }
        (d24, d7)
    }

    pub fn prune(&mut self, now: f64) {
        let hour = (now.max(0.0).floor() as u64) / 3600;
        let min_hour = hour.saturating_sub(KEEP_HOURS.saturating_sub(1));
        for entry in self.apps.values_mut() {
            while entry.hours.front().is_some_and(|(h, _)| *h < min_hour) {
                entry.hours.pop_front();
            }
        }
        self.apps.retain(|_, e| !e.hours.is_empty());
        if self.apps.len() > MAX_APPS_SAVED {
            let mut ranked: Vec<(String, u64)> = self
                .apps
                .iter()
                .map(|(k, e)| {
                    let sum = e
                        .hours
                        .iter()
                        .fold(0u64, |acc, (_, b)| acc.saturating_add(*b));
                    (k.clone(), sum)
                })
                .collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let keep: std::collections::HashSet<String> = ranked
                .into_iter()
                .take(MAX_APPS_SAVED)
                .map(|(k, _)| k)
                .collect();
            self.apps.retain(|k, _| keep.contains(k));
        }
    }
}

/// Parses `/proc/<pid>/io` text into `(read_bytes, net_write_bytes)`.
pub fn parse_proc_io(text: &str) -> Option<(u64, u64)> {
    let mut read_bytes = None;
    let mut write_bytes = None;
    let mut cancelled = 0u64;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let Ok(n) = v.trim().parse::<u64>() else {
            continue;
        };
        match k.trim() {
            "read_bytes" => read_bytes = Some(n),
            "write_bytes" => write_bytes = Some(n),
            "cancelled_write_bytes" => cancelled = n,
            _ => {}
        }
    }
    if read_bytes.is_none() && write_bytes.is_none() {
        return None;
    }
    Some((
        read_bytes.unwrap_or(0),
        write_bytes.unwrap_or(0).saturating_sub(cancelled),
    ))
}

/// Parses cgroup v2 `io.stat` into `(rbytes, wbytes)`.
/// Filters to `physical_majors` when provided; otherwise skips loop (`7`) and
/// device-mapper (`253`) lines if any other major is present to avoid double counting.
pub fn parse_cgroup_io_stat(text: &str, physical_majors: &[u32]) -> Option<(u64, u64)> {
    let mut rows: Vec<(u32, u64, u64)> = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let Some(dev) = it.next() else {
            continue;
        };
        let Some((maj_s, _min_s)) = dev.split_once(':') else {
            continue;
        };
        let Ok(major) = maj_s.parse::<u32>() else {
            continue;
        };
        let mut rb = 0u64;
        let mut wb = 0u64;
        for tok in it {
            if let Some(v) = tok.strip_prefix("rbytes=") {
                rb = v.parse::<u64>().unwrap_or(0);
            } else if let Some(v) = tok.strip_prefix("wbytes=") {
                wb = v.parse::<u64>().unwrap_or(0);
            }
        }
        rows.push((major, rb, wb));
    }
    if rows.is_empty() {
        return None;
    }
    let has_other = rows.iter().any(|(m, _, _)| *m != 7 && *m != 253);
    let mut total_r = 0u64;
    let mut total_w = 0u64;
    let mut matched = false;
    for (maj, rb, wb) in rows {
        let keep = if !physical_majors.is_empty() {
            physical_majors.contains(&maj)
        } else {
            !has_other || (maj != 7 && maj != 253)
        };
        if keep {
            total_r = total_r.saturating_add(rb);
            total_w = total_w.saturating_add(wb);
            matched = true;
        }
    }
    matched.then_some((total_r, total_w))
}

#[cfg(target_os = "linux")]
fn physical_block_majors(sys: &Path) -> Vec<u32> {
    let mut majors = Vec::new();
    let Ok(rd) = std::fs::read_dir(sys.join("block")) else {
        return majors;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if s.starts_with("loop")
            || s.starts_with("ram")
            || s.starts_with("zram")
            || s.starts_with("dm-")
            || s.starts_with("sr")
        {
            continue;
        }
        if let Some(raw) = super::read_trim(e.path().join("dev")) {
            if let Some((maj_s, _)) = raw.split_once(':') {
                if let Ok(maj) = maj_s.parse::<u32>() {
                    if !majors.contains(&maj) {
                        majors.push(maj);
                    }
                }
            }
        }
    }
    majors.sort_unstable();
    majors
}

#[cfg(target_os = "linux")]
fn read_cgroup_io(path: &str, majors: &[u32]) -> Option<(u64, u64)> {
    let full = format!("/sys/fs/cgroup{path}/io.stat");
    let text = super::read(full)?;
    parse_cgroup_io_stat(&text, majors)
}

#[cfg(target_os = "linux")]
fn read_pid_io(pid: u32) -> Option<(u64, u64)> {
    let mut buf = [0u8; 512];
    let text = super::read_small(format!("/proc/{pid}/io"), &mut buf)?;
    parse_proc_io(text)
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct RateState {
    read_bps: f64,
    write_bps: f64,
    detail: String,
    from_cgroup: bool,
    procs: usize,
}

/// Tracks per-app I/O write/read rates and persists rolling 7-day write totals.
#[cfg_attr(not(target_os = "linux"), derive(Default))]
pub struct IoTracker {
    #[cfg(target_os = "linux")]
    prev_cg: HashMap<String, (u64, u64)>,
    #[cfg(target_os = "linux")]
    prev_pid: HashMap<(u32, u64), (u64, u64)>,
    #[cfg(target_os = "linux")]
    rates: HashMap<String, RateState>,
    #[cfg(target_os = "linux")]
    last_at: Option<Instant>,
    #[cfg(target_os = "linux")]
    majors: Vec<u32>,
    history: IoHistory,
    loaded: bool,
}

#[cfg(target_os = "linux")]
impl Default for IoTracker {
    fn default() -> Self {
        Self {
            prev_cg: HashMap::new(),
            prev_pid: HashMap::new(),
            rates: HashMap::new(),
            last_at: None,
            majors: physical_block_majors(Path::new("/sys")),
            history: IoHistory::default(),
            loaded: false,
        }
    }
}

impl IoTracker {
    pub fn ensure_loaded(&mut self, now: f64) {
        if !self.loaded {
            self.loaded = true;
            self.history = IoHistory::load(&crate::paths::io_totals_file(), now);
        }
    }

    pub fn history(&self) -> &IoHistory {
        &self.history
    }

    #[cfg(not(target_os = "linux"))]
    pub fn sample_table(&mut self, _table: &ProcTable, _now: f64) -> Vec<IoApp> {
        vec![]
    }

    #[cfg(target_os = "linux")]
    pub fn sample_table(&mut self, table: &ProcTable, now: f64) -> Vec<IoApp> {
        self.ensure_loaded(now);
        let t_now = Instant::now();
        let dt = self
            .last_at
            .map(|p| t_now.duration_since(p).as_secs_f64())
            .filter(|d| *d > 0.05 && *d <= RESET_GAP_SECS);
        self.last_at = Some(t_now);
        if dt.is_none() {
            self.prev_cg.clear();
            self.prev_pid.clear();
            self.rates.clear();
        }

        // Group processes by cgroup_id so we read each cgroup `io.stat` once.
        let mut by_cg: HashMap<usize, Vec<&apps::ProcEntry>> = HashMap::new();
        for p in &table.procs {
            if p.is_kthread {
                continue;
            }
            by_cg.entry(p.cgroup_id).or_default().push(p);
        }

        let mut next_cg: HashMap<String, (u64, u64)> = HashMap::new();
        let mut next_pid: HashMap<(u32, u64), (u64, u64)> = HashMap::new();
        let mut deltas: HashMap<String, (u64, u64, String, bool, usize)> = HashMap::new();
        let mut active_procs: HashMap<String, (String, bool, usize)> = HashMap::new();

        for (cg_id, procs) in &by_cg {
            let cg = &table.cgroups[*cg_id];
            if cg.is_root {
                continue;
            }
            let cg_io = match &cg.group {
                Group::Cgroup { .. } => read_cgroup_io(&cg.path, &self.majors),
                Group::Process => None,
            };
            match (&cg.group, cg_io) {
                (Group::Cgroup { name, detail, .. }, Some(cur)) => {
                    let fallback = procs
                        .iter()
                        .find(|p| !p.comm.is_empty())
                        .map(|p| p.comm.as_str())
                        .unwrap_or("unknown");
                    let disp = apps::display_name(name.as_deref().unwrap_or(fallback), detail);
                    let prev = self.prev_cg.get(&cg.path).copied();
                    next_cg.insert(cg.path.clone(), cur);
                    let ap = active_procs
                        .entry(disp.clone())
                        .or_insert_with(|| (detail.to_string(), true, 0));
                    ap.2 += procs.len();
                    if let Some((pr, pw)) = prev {
                        let dr = cur.0.saturating_sub(pr);
                        let dw = cur.1.saturating_sub(pw);
                        if dr > 0 || dw > 0 {
                            let e =
                                deltas
                                    .entry(disp)
                                    .or_insert((0, 0, detail.to_string(), true, 0));
                            e.0 = e.0.saturating_add(dr);
                            e.1 = e.1.saturating_add(dw);
                            e.4 += procs.len();
                        }
                    }
                }
                _ => {
                    // Fallback to per-process `/proc/<pid>/io`.
                    let (group_name, detail) = match &cg.group {
                        Group::Cgroup { name, detail, .. } => (name.as_deref(), *detail),
                        Group::Process => (None, "process"),
                    };
                    for p in procs {
                        let raw_name = group_name.unwrap_or(if p.comm.is_empty() {
                            "unknown"
                        } else {
                            p.comm.as_str()
                        });
                        let disp = apps::display_name(raw_name, detail);
                        let ap = active_procs
                            .entry(disp.clone())
                            .or_insert_with(|| (detail.to_string(), false, 0));
                        ap.2 += 1;
                        let Some(cur) = read_pid_io(p.pid) else {
                            continue;
                        };
                        let key = (p.pid, p.start_time);
                        let prev = self.prev_pid.get(&key).copied();
                        next_pid.insert(key, cur);
                        if let Some((pr, pw)) = prev {
                            let dr = cur.0.saturating_sub(pr);
                            let dw = cur.1.saturating_sub(pw);
                            if dr > 0 || dw > 0 {
                                let e = deltas.entry(disp).or_insert((
                                    0,
                                    0,
                                    detail.to_string(),
                                    false,
                                    0,
                                ));
                                e.0 = e.0.saturating_add(dr);
                                e.1 = e.1.saturating_add(dw);
                                e.4 += 1;
                            }
                        }
                    }
                }
            }
        }
        self.prev_cg = next_cg;
        self.prev_pid = next_pid;

        if let Some(dt) = dt {
            let alpha = 1.0 - (-dt / SMOOTH_SECS).exp();
            // Decay existing rates.
            for (name, st) in &mut self.rates {
                let (dr, dw) = deltas
                    .get(name)
                    .map(|v| (v.0 as f64 / dt, v.1 as f64 / dt))
                    .unwrap_or((0.0, 0.0));
                st.read_bps += (dr - st.read_bps) * alpha;
                st.write_bps += (dw - st.write_bps) * alpha;
                if let Some((detail, from_cg, procs)) = active_procs.get(name) {
                    st.detail = detail.clone();
                    st.from_cgroup = *from_cg;
                    st.procs = *procs;
                }
            }
            for (name, (dr, dw, detail, from_cg, _)) in deltas {
                self.history.add(&name, &detail, dw, now);
                let procs = active_procs.get(&name).map_or(0, |a| a.2);
                self.rates.entry(name).or_insert(RateState {
                    read_bps: (dr as f64 / dt) * alpha,
                    write_bps: (dw as f64 / dt) * alpha,
                    detail,
                    from_cgroup: from_cg,
                    procs,
                });
            }
            self.rates.retain(|k, st| {
                st.read_bps >= 1.0 || st.write_bps >= 1.0 || active_procs.contains_key(k)
            });
        }

        let mut names: std::collections::BTreeSet<String> =
            self.history.apps.keys().cloned().collect();
        names.extend(self.rates.keys().cloned());
        let mut out: Vec<IoApp> = names
            .into_iter()
            .filter_map(|name| {
                let (w24, w7d) = self.history.totals(&name, now);
                let rate = self.rates.get(&name);
                let write_bps = rate.map_or(0.0, |r| r.write_bps);
                let read_bps = rate.map_or(0.0, |r| r.read_bps);
                if w24 == 0 && w7d == 0 && write_bps < 1.0 && read_bps < 1.0 {
                    return None;
                }
                let detail = rate
                    .map(|r| r.detail.clone())
                    .or_else(|| self.history.apps.get(&name).map(|b| b.detail.clone()))
                    .unwrap_or_default();
                let from_cgroup = rate.is_some_and(|r| r.from_cgroup);
                let procs = rate.map_or(0, |r| r.procs);
                Some(IoApp {
                    name,
                    detail,
                    write_bps,
                    read_bps,
                    written_24h: w24,
                    written_7d: w7d,
                    from_cgroup,
                    procs,
                })
            })
            .collect();
        out.sort_by(|a, b| {
            b.written_24h
                .cmp(&a.written_24h)
                .then_with(|| {
                    b.write_bps
                        .partial_cmp(&a.write_bps)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.written_7d.cmp(&a.written_7d))
                .then_with(|| a.name.cmp(&b.name))
        });
        out.truncate(MAX_APPS_EMITTED);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_io_subtracting_cancelled_writes() {
        let sample = "\
rchar: 167405
wchar: 26483
syscr: 156
syscw: 65
read_bytes: 8192
write_bytes: 40960
cancelled_write_bytes: 4096
";
        assert_eq!(parse_proc_io(sample), Some((8192, 36864)));
        assert_eq!(parse_proc_io("rchar: 10\nwchar: 5\n"), None);
    }

    #[test]
    fn parses_cgroup_io_stat_and_skips_virtual_layers() {
        let sample = "\
7:0 rbytes=5129728 wbytes=693082112 rios=747 wios=891 dbytes=0 dios=0
253:0 rbytes=55749697536 wbytes=94314565632 rios=13610325 wios=20617674 dbytes=0 dios=0
259:4 rbytes=1000 wbytes=2000 rios=1 wios=2 dbytes=0 dios=0
259:0 rbytes=500 wbytes=300 rios=1 wios=1 dbytes=0 dios=0
";
        // Auto-skips loop (7) and dm (253) when NVMe (259) is present.
        assert_eq!(parse_cgroup_io_stat(sample, &[]), Some((1500, 2300)));
        assert_eq!(parse_cgroup_io_stat(sample, &[259]), Some((1500, 2300)));
        assert_eq!(parse_cgroup_io_stat("", &[259]), None);
    }

    #[test]
    fn io_history_accumulates_and_prunes_by_hour() {
        let mut h = IoHistory::default();
        let base = 1_798_588_800.0;
        h.add("plos-origins build", "Switchyard", 1000, base);
        h.add("plos-origins build", "Switchyard", 2500, base + 60.0);
        h.add(
            "plos-origins build",
            "Switchyard",
            5000,
            base + 30.0 * 3600.0,
        );
        assert_eq!(
            h.totals("plos-origins build", base + 30.0 * 3600.0),
            (5000, 8500)
        );
        // Past 7 days drops old buckets.
        h.prune(base + 9.0 * 86_400.0);
        assert_eq!(
            h.totals("plos-origins build", base + 9.0 * 86_400.0),
            (0, 0)
        );
    }
}
