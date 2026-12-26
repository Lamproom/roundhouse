//! CPU by app, and load on each core.
//!
//! An app's cgroup keeps its own CPU counter (`cpu.stat`, `usage_usec`), so
//! the honest answer to "who is using the CPU" is the same grouping memory
//! by app uses: forty Chrome processes are one line, and a build that starts
//! and reaps a thousand compilers between two samples still adds up, since
//! the counter keeps the time of children that already exited. Processes in
//! a shared scope (the compositor's session) are counted from
//! `/proc/<pid>/stat` and grouped by name, the way memory by app does.
//!
//! The cgroup also says whether the work matters to you: a group at idle
//! weight (`cpu.weight` 1, `cpu.idle` 1, which `lowprio` and Switchyard set)
//! or running at nice 10 and up only gets cycles nobody else wants. Its own
//! `cpu.pressure` says whether it is waiting for a turn, and `cpu.max` with
//! `nr_throttled` whether a cap is holding it back.

use super::apps::{self, Group, Proc};
use super::{read, read_trim};
use crate::model::{Command, Core, CpuApp, ThreadLoad};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Samples further apart than this start the counts over: an average over
/// minutes says nothing about now. Wide enough for the five-second samples
/// the lamp takes while the drawer is closed.
const STALE: Duration = Duration::from_secs(6);
/// The time constant of an app's smoothed load, which orders the list so it
/// does not reshuffle every second.
const SMOOTH: f64 = 5.0;
/// An app whose cgroup went away stays this long as a shadow.
const LINGER: Duration = Duration::from_secs(10);
/// Apps quieter than this, in cores, are left out.
const QUIET: f32 = 0.005;
/// An app this busy, in cores, names its busiest commands.
const COMMANDS_FROM: f32 = 0.5;
/// A group's own CPU pressure (some, avg10) worth saying.
const WAITING: f32 = 5.0;
/// Apps kept in the snapshot.
const KEEP: usize = 24;

/// One thread's counters from `/proc/stat`, in ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ThreadTimes {
    pub nice: u64,
    /// Idle and iowait.
    pub idle: u64,
    pub total: u64,
}

/// The `cpuN` lines of `/proc/stat`, by thread number.
pub fn parse_threads(text: &str) -> Vec<(usize, ThreadTimes)> {
    text.lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("cpu")?;
            let (id, vals) = rest.split_once(' ')?;
            let id: usize = id.parse().ok()?;
            let v: Vec<u64> = vals
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
            if v.len() < 5 {
                return None;
            }
            Some((
                id,
                ThreadTimes {
                    nice: v[1],
                    idle: v[3] + v[4],
                    total: v.iter().take(8).sum(),
                },
            ))
        })
        .collect()
}

/// Percent busy and percent busy at nice, for each thread between two
/// samples.
pub fn thread_loads(
    prev: &[(usize, ThreadTimes)],
    cur: &[(usize, ThreadTimes)],
) -> Vec<(usize, f32, f32)> {
    cur.iter()
        .filter_map(|(id, c)| {
            let p = prev.iter().find(|(i, _)| i == id)?.1;
            let dt = c.total.saturating_sub(p.total);
            if dt == 0 {
                return Some((*id, 0.0, 0.0));
            }
            let di = c.idle.saturating_sub(p.idle).min(dt);
            let dn = c.nice.saturating_sub(p.nice).min(dt - di);
            Some((
                *id,
                (1.0 - di as f32 / dt as f32) * 100.0,
                dn as f32 / dt as f32 * 100.0,
            ))
        })
        .collect()
}

/// A kernel CPU list ("1-7,9-15") as thread numbers.
pub fn parse_cpu_list(text: &str) -> Vec<usize> {
    let mut out = vec![];
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) {
                    out.extend(a..=b);
                }
            }
            None => out.extend(part.parse::<usize>().ok()),
        }
    }
    out
}

/// Threads grouped into physical cores by each thread's sibling list,
/// ordered by their first thread. A thread with no list is a core of its
/// own.
pub fn group_cores(
    threads: &[usize],
    siblings: impl Fn(usize) -> Option<String>,
) -> Vec<Vec<usize>> {
    let mut cores: Vec<Vec<usize>> = vec![];
    for &t in threads {
        if cores.iter().any(|c| c.contains(&t)) {
            continue;
        }
        let mut core: Vec<usize> = siblings(t)
            .map(|s| parse_cpu_list(&s))
            .unwrap_or_default()
            .into_iter()
            .filter(|x| threads.contains(x))
            .collect();
        if !core.contains(&t) {
            core = vec![t];
        }
        core.sort_unstable();
        cores.push(core);
    }
    cores.sort_by_key(|c| c.first().copied());
    cores
}

/// A cgroup's `cpu.stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CgroupCpu {
    pub usage_usec: u64,
    pub nice_usec: Option<u64>,
    pub nr_throttled: u64,
}

pub fn parse_cpu_stat(text: &str) -> Option<CgroupCpu> {
    let mut out = CgroupCpu::default();
    let mut seen = false;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(' ') else {
            continue;
        };
        let Ok(v) = v.trim().parse::<u64>() else {
            continue;
        };
        match k {
            "usage_usec" => {
                out.usage_usec = v;
                seen = true;
            }
            "nice_usec" => out.nice_usec = Some(v),
            "nr_throttled" => out.nr_throttled = v,
            _ => {}
        }
    }
    seen.then_some(out)
}

/// A cgroup's `cpu.max` in cores: "800000 100000" is 8, "max 100000" is
/// none.
pub fn parse_cpu_max(text: &str) -> Option<f32> {
    let mut it = text.split_whitespace();
    let quota: f32 = it.next()?.parse().ok()?;
    let period: f32 = it.next()?.parse().ok()?;
    (period > 0.0).then_some(quota / period)
}

/// What a process's `/proc/<pid>/stat` says about its CPU.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PidStat {
    pub comm: String,
    /// utime + stime, in clock ticks.
    pub ticks: u64,
    pub nice: i64,
}

pub fn parse_pid_stat(text: &str) -> Option<PidStat> {
    // The name sits in parentheses and may hold spaces or parentheses of
    // its own, so the fields start after the last ')'.
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let comm = crate::printable(text.get(open + 1..close)?);
    let f: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    // Field 3 (state) is f[0]: utime is field 14, stime 15, nice 19.
    let utime: u64 = f.get(11)?.parse().ok()?;
    let stime: u64 = f.get(12)?.parse().ok()?;
    let nice: i64 = f.get(16)?.parse().ok()?;
    Some(PidStat {
        comm,
        ticks: utime + stime,
        nice,
    })
}

fn clock_ticks() -> f64 {
    #[cfg(unix)]
    {
        let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if t > 0 {
            return t as f64;
        }
    }
    100.0
}

/// The user's own systemd manager, whose cpuset fences the desktop's apps
/// off some cores (keeping them for the compositor).
fn user_manager() -> Option<String> {
    #[cfg(unix)]
    {
        let uid = unsafe { libc::getuid() };
        Some(format!(
            "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
        ))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Load per core from `/proc/stat`, with the core layout read once.
#[derive(Default)]
pub struct CoreReader {
    prev: Vec<(usize, ThreadTimes)>,
    /// Each core's threads, and whether apps are fenced off it.
    layout: Vec<(Vec<usize>, bool)>,
}

impl CoreReader {
    /// Clears previous thread counters so the next open sample does not
    /// average load across the closed interval.
    pub fn reset(&mut self) {
        self.prev.clear();
    }

    /// Each core's threads since the last call. `stat` is `/proc/stat`.
    pub fn sample(&mut self, stat: &str) -> Vec<Core> {
        let cur = parse_threads(stat);
        let known: usize = self.layout.iter().map(|(t, _)| t.len()).sum();
        if known != cur.len() {
            let ids: Vec<usize> = cur.iter().map(|(i, _)| *i).collect();
            let cores = group_cores(&ids, |t| {
                read_trim(format!(
                    "/sys/devices/system/cpu/cpu{t}/topology/thread_siblings_list"
                ))
            });
            let allowed: Vec<usize> = user_manager()
                .and_then(|m| read_trim(format!("{m}/cpuset.cpus.effective")))
                .map(|s| parse_cpu_list(&s))
                .unwrap_or_default();
            self.layout = cores
                .into_iter()
                .map(|c| {
                    let fenced = !allowed.is_empty() && c.iter().all(|t| !allowed.contains(t));
                    (c, fenced)
                })
                .collect();
        }
        let loads = thread_loads(&self.prev, &cur);
        self.prev = cur;
        if loads.is_empty() {
            return vec![];
        }
        self.layout
            .iter()
            .map(|(threads, fenced)| Core {
                threads: threads
                    .iter()
                    .map(|t| {
                        let (busy, nice) = loads
                            .iter()
                            .find(|(i, _, _)| i == t)
                            .map(|(_, b, n)| (*b, *n))
                            .unwrap_or_default();
                        ThreadLoad {
                            cpu: *t,
                            busy,
                            nice,
                        }
                    })
                    .collect(),
                fenced: *fenced,
            })
            .collect()
    }
}

/// One group's CPU since the last sample, before merging by name.
#[derive(Debug, Default)]
struct Part {
    name: String,
    detail: String,
    cores: f32,
    yields: bool,
    cap: Option<f32>,
    capped: bool,
    waiting: Option<f32>,
    procs: usize,
    /// Command name to (ticks, processes that used any).
    commands: HashMap<String, (u64, usize)>,
}

/// Ticks a group's processes used, for its commands and how much of it ran
/// at nice.
#[derive(Debug, Default)]
struct Ticks {
    name: Option<String>,
    detail: &'static str,
    procs: usize,
    total: u64,
    nice: u64,
    commands: HashMap<String, (u64, usize)>,
}

impl Ticks {
    fn add(&mut self, st: &PidStat, used: u64) {
        self.procs += 1;
        self.total += used;
        if st.nice >= 10 {
            self.nice += used;
        }
        let e = self.commands.entry(st.comm.clone()).or_default();
        e.0 += used;
        if used > 0 {
            e.1 += 1;
        }
    }

    fn mostly_nice(&self) -> bool {
        self.total > 0 && self.nice * 2 > self.total
    }
}

/// An app seen recently.
#[derive(Debug)]
struct Seen {
    name: String,
    detail: String,
    recent: f32,
    gone_for: Duration,
}

/// Minimum ungrouped CPU load (in cores) worth falling back to `/proc`.
const UNGROUPED_MIN_CORES: f32 = 0.5;

struct FoundCgroup {
    dir: PathBuf,
    path: String,
    name: Option<String>,
    detail: &'static str,
    stat: CgroupCpu,
}

/// Walks cgroup v2 directories down to the first app, service, container,
/// scope, or Switchyard frontier so parent counters are never double-counted.
fn walk_cgroups(root: &Path, rel: &str, out: &mut Vec<FoundCgroup>) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
        if !e.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let fname = e.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        let child_dir = e.path();
        let child_rel = if rel == "/" {
            format!("/{name_str}")
        } else {
            format!("{rel}/{name_str}")
        };
        match apps::classify(&child_rel) {
            Group::Cgroup { path, name, detail } => {
                if let Some(stat) =
                    read(child_dir.join("cpu.stat")).and_then(|s| parse_cpu_stat(&s))
                {
                    out.push(FoundCgroup {
                        dir: child_dir,
                        path,
                        name,
                        detail,
                        stat,
                    });
                }
            }
            Group::Process => walk_cgroups(&child_dir, &child_rel, out),
        }
    }
}

/// What one sample needs from the last: each cgroup's and process's
/// counters, and each app's smoothed load.
#[derive(Default)]
pub struct Tracker {
    prev_at: Option<Instant>,
    prev_groups: HashMap<String, CgroupCpu>,
    prev_pids: HashMap<u32, u64>,
    pids_fresh: bool,
    /// By lowercase name.
    seen: HashMap<String, Seen>,
}

impl Tracker {
    /// Lightweight hot-CPU attribution using only `/sys/fs/cgroup` leaf
    /// cgroups. Returns `None` when the kernel lacks `nice_usec` or ungrouped
    /// CPU is significant enough to require a full `/proc` walk.
    pub fn sample_cgroup_first(&mut self, total_busy_cores: f32) -> Option<Vec<CpuApp>> {
        self.sample_cgroup_first_at(
            Path::new("/sys/fs/cgroup"),
            Path::new("/proc"),
            total_busy_cores,
        )
    }

    fn sample_cgroup_first_at(
        &mut self,
        cgroup_root: &Path,
        proc_root: &Path,
        total_busy_cores: f32,
    ) -> Option<Vec<CpuApp>> {
        let mut found = Vec::new();
        walk_cgroups(cgroup_root, "/", &mut found);
        if found.iter().any(|g| g.stat.nice_usec.is_none()) {
            return None;
        }
        let now = Instant::now();
        let gap = self.prev_at.map(|t| now - t).filter(|g| *g <= STALE);
        let secs = gap.map(|g| g.as_secs_f64()).unwrap_or(1.0).max(0.05);
        let mut next = HashMap::with_capacity(found.len());
        let mut deltas: Vec<(FoundCgroup, u64, u64, f32)> = Vec::with_capacity(found.len());
        let mut grouped_cores = 0.0f32;
        for g in found {
            let prev = self.prev_groups.get(&g.path).copied();
            let used = g
                .stat
                .usage_usec
                .saturating_sub(prev.map(|p| p.usage_usec).unwrap_or(0));
            let dnice = g
                .stat
                .nice_usec
                .unwrap_or(0)
                .saturating_sub(prev.and_then(|p| p.nice_usec).unwrap_or(0));
            let cores = (used as f64 / 1e6 / secs) as f32;
            grouped_cores += cores;
            next.insert(g.path.clone(), g.stat);
            deltas.push((g, used, dnice, cores));
        }
        if gap.is_none() {
            if next.is_empty() && total_busy_cores >= UNGROUPED_MIN_CORES {
                return None;
            }
            self.prev_at = Some(now);
            self.prev_groups = next;
            self.prev_pids.clear();
            self.pids_fresh = false;
            self.seen.clear();
            return Some(vec![]);
        }
        let ungrouped = (total_busy_cores - grouped_cores).max(0.0);
        if ungrouped >= UNGROUPED_MIN_CORES && ungrouped * 2.0 >= ungrouped + grouped_cores {
            return None;
        }
        let mut parts = Vec::new();
        for (g, used, dnice, cores) in deltas {
            if used == 0 {
                continue;
            }
            let idle_weight = read_trim(g.dir.join("cpu.weight")).as_deref() == Some("1")
                || read_trim(g.dir.join("cpu.idle")).as_deref() == Some("1");
            let mostly_nice = dnice.saturating_mul(2) > used;
            let raw_name = g.name.or_else(|| {
                let pid = read(g.dir.join("cgroup.procs"))?
                    .lines()
                    .find_map(|l| l.trim().parse::<u32>().ok())?;
                read_trim(proc_root.join(pid.to_string()).join("comm"))
            });
            parts.push(Part {
                name: apps::display_name(raw_name.as_deref().unwrap_or("scope"), g.detail),
                detail: g.detail.into(),
                cores,
                yields: idle_weight || mostly_nice,
                ..Default::default()
            });
        }
        self.prev_at = Some(now);
        self.prev_groups = next;
        self.prev_pids.clear();
        self.pids_fresh = false;
        Some(self.settle(merge(parts), gap.unwrap_or_default()))
    }

    /// CPU by app since the last call, busiest first by its smoothed load.
    /// The first call, and one long after the last, only sets the counters.
    pub fn sample(&mut self, procs: &[Proc]) -> Vec<CpuApp> {
        let now = Instant::now();
        let gap = self.prev_at.map(|t| now - t).filter(|g| *g <= STALE);
        let pids_fresh = self.pids_fresh && gap.is_some();
        self.prev_at = Some(now);
        let secs = gap.map(|g| g.as_secs_f64()).unwrap_or(1.0).max(0.05);
        let tick = clock_ticks();

        let mut groups: HashMap<String, Ticks> = HashMap::new();
        let mut by_name: HashMap<String, Ticks> = HashMap::new();
        let mut pids = HashMap::with_capacity(procs.len());
        for p in procs {
            let Some(st) = read(format!("/proc/{}/stat", p.pid)).and_then(|t| parse_pid_stat(&t))
            else {
                continue;
            };
            // A process new since the last sample spent all its time in it,
            // unless we just switched from cgroup-first mode without pid baselines.
            let used = if pids_fresh {
                st.ticks
                    .saturating_sub(self.prev_pids.get(&p.pid).copied().unwrap_or(0))
            } else {
                0
            };
            pids.insert(p.pid, st.ticks);
            match apps::classify(&p.cgroup) {
                Group::Cgroup { path, name, detail } => {
                    let e = groups.entry(path).or_default();
                    if e.name.is_none() {
                        e.name = name.or_else(|| Some(st.comm.clone()));
                        e.detail = detail;
                    }
                    e.add(&st, used);
                }
                Group::Process => {
                    // Kernel threads live in the root cgroup.
                    let (key, detail) = if p.cgroup == "/" {
                        ("Kernel".to_string(), "threads")
                    } else {
                        (apps::title(&st.comm), "process")
                    };
                    let e = by_name.entry(key.to_lowercase()).or_default();
                    if e.name.is_none() {
                        e.name = Some(key);
                        e.detail = detail;
                    }
                    e.add(&st, used);
                }
            }
        }
        self.prev_pids = pids;
        self.pids_fresh = true;

        let mut parts: Vec<Part> = vec![];
        let mut next = HashMap::with_capacity(groups.len());
        for (path, t) in groups {
            let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
            let Some(stat) = read(dir.join("cpu.stat")).and_then(|s| parse_cpu_stat(&s)) else {
                continue;
            };
            let prev = self.prev_groups.get(&path).copied();
            next.insert(path, stat);
            // A cgroup new since the last sample spent all its time in it.
            let used = stat
                .usage_usec
                .saturating_sub(prev.map(|p| p.usage_usec).unwrap_or(0));
            let idle_weight = read_trim(dir.join("cpu.weight")).as_deref() == Some("1")
                || read_trim(dir.join("cpu.idle")).as_deref() == Some("1");
            let mostly_nice = if pids_fresh {
                t.mostly_nice()
            } else {
                stat.nice_usec
                    .zip(prev.and_then(|p| p.nice_usec))
                    .is_some_and(|(cur, old)| {
                        let dnice = cur.saturating_sub(old);
                        used > 0 && dnice.saturating_mul(2) > used
                    })
            };
            let waiting = read(dir.join("cpu.pressure"))
                .and_then(|s| super::procfs::parse_psi(&s))
                .map(|p| p.some10)
                .filter(|w| *w >= WAITING);
            parts.push(Part {
                name: apps::display_name(t.name.as_deref().unwrap_or("unknown"), t.detail),
                detail: t.detail.into(),
                cores: (used as f64 / 1e6 / secs) as f32,
                yields: idle_weight || mostly_nice,
                cap: read_trim(dir.join("cpu.max")).and_then(|s| parse_cpu_max(&s)),
                capped: prev.is_some_and(|p| stat.nr_throttled > p.nr_throttled),
                waiting,
                procs: t.procs,
                commands: t.commands,
            });
        }
        self.prev_groups = next;
        for (_, t) in by_name {
            parts.push(Part {
                name: t.name.clone().unwrap_or_default(),
                detail: t.detail.into(),
                cores: (t.total as f64 / tick / secs) as f32,
                yields: t.mostly_nice(),
                procs: t.procs,
                commands: t.commands.clone(),
                ..Default::default()
            });
        }

        if gap.is_none() {
            self.seen.clear();
            return vec![];
        }
        self.settle(merge(parts), gap.unwrap_or_default())
    }

    /// Smooths each app's load, keeps apps whose cgroup went away as
    /// shadows for a while, and orders the list by the smoothed load.
    fn settle(&mut self, mut list: Vec<CpuApp>, step: Duration) -> Vec<CpuApp> {
        let alpha = (1.0 - (-step.as_secs_f64() / SMOOTH).exp()) as f32;
        for a in &mut list {
            let e = self
                .seen
                .entry(a.name.to_lowercase())
                .or_insert_with(|| Seen {
                    name: a.name.clone(),
                    detail: a.detail.clone(),
                    recent: a.cores,
                    gone_for: Duration::ZERO,
                });
            e.recent += alpha * (a.cores - e.recent);
            e.gone_for = Duration::ZERO;
            e.detail = a.detail.clone();
            a.recent = e.recent;
        }
        let here: std::collections::HashSet<String> =
            list.iter().map(|a| a.name.to_lowercase()).collect();
        self.seen.retain(|key, e| {
            if here.contains(key) {
                return true;
            }
            e.gone_for += step;
            e.recent *= 1.0 - alpha;
            e.gone_for <= LINGER
        });
        for (key, e) in &self.seen {
            if !here.contains(key) && e.recent >= QUIET {
                list.push(CpuApp {
                    name: e.name.clone(),
                    detail: e.detail.clone(),
                    recent: e.recent,
                    gone: true,
                    ..Default::default()
                });
            }
        }
        list.retain(|a| a.gone || a.recent >= QUIET || a.cores >= QUIET);
        list.sort_by(|x, y| {
            y.recent
                .partial_cmp(&x.recent)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(x.gone.cmp(&y.gone))
                .then(x.name.cmp(&y.name))
        });
        list.truncate(KEEP);
        list
    }
}

/// Parts with the same name (case-insensitive) are one app, so Chrome's
/// scope and stray `chrome` processes in the session add up to one line.
fn merge(parts: Vec<Part>) -> Vec<CpuApp> {
    // By lowercase name: the app, the cores that yield, and its commands.
    type Merged = (CpuApp, f32, HashMap<String, (u64, usize)>);
    let mut merged: HashMap<String, Merged> = HashMap::new();
    for p in parts {
        let e = merged.entry(p.name.to_lowercase()).or_insert_with(|| {
            (
                CpuApp {
                    name: p.name.clone(),
                    detail: p.detail.clone(),
                    ..Default::default()
                },
                0.0,
                HashMap::new(),
            )
        });
        let (a, yielding, commands) = e;
        a.cores += p.cores;
        a.procs += p.procs;
        if p.yields {
            *yielding += p.cores;
            // An idle app keeps its weight's answer.
            a.yields |= p.cores == 0.0 && a.cores == 0.0;
        }
        a.cap = a.cap.or(p.cap);
        a.capped |= p.capped;
        a.waiting = match (a.waiting, p.waiting) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (x, y) => x.or(y),
        };
        for (c, (t, n)) in p.commands {
            let e = commands.entry(c).or_default();
            e.0 += t;
            e.1 += n;
        }
    }
    merged
        .into_values()
        .map(|(mut a, yielding, commands)| {
            if a.cores > 0.0 {
                a.yields = yielding * 2.0 > a.cores;
            }
            if a.cores >= COMMANDS_FROM {
                a.commands = busiest(&a.name, commands);
            }
            a
        })
        .collect()
}

/// The two commands that used the most, unless the only busy one is the app
/// itself ("Chrome" running `chrome` says nothing new).
fn busiest(app: &str, commands: HashMap<String, (u64, usize)>) -> Vec<Command> {
    let mut list: Vec<(String, u64, usize)> = commands
        .into_iter()
        .filter(|(_, (t, _))| *t > 0)
        .map(|(c, (t, n))| (c, t, n))
        .collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    if list.len() == 1 && list[0].0.eq_ignore_ascii_case(app) {
        return vec![];
    }
    list.into_iter()
        .take(2)
        .map(|(name, _, procs)| Command {
            name,
            procs: procs.max(1),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first lines of a 16-thread Ryzen's `/proc/stat` while a nice-19
    /// build ran on threads 1-7 and 9-15.
    const STAT_A: &str = "cpu  21242837 93949033 7327814 725145126 1009871 1203841 527141 0 0 0
cpu0 396579 113 85278 52562211 31503 30832 94157 0 0 0
cpu1 2654170 6909353 753155 42651950 154461 77413 21902 0 0 0
cpu8 420691 13 91021 52486732 31786 32536 4586 0 0 0
cpu9 1728212 8451410 760102 41971244 62050 202118 14175 0 0 0
intr 9235816442 126 0 0
";
    const STAT_B: &str = "cpu  21243037 93950633 7327914 725145926 1009871 1203841 527141 0 0 0
cpu0 396580 113 85279 52562409 31503 30832 94157 0 0 0
cpu1 2654175 6909548 753155 42651950 154461 77413 21902 0 0 0
cpu8 420692 13 91021 52486931 31786 32536 4586 0 0 0
cpu9 1728214 8451606 760102 41971244 62050 202118 14175 0 0 0
intr 9235816442 126 0 0
";

    #[test]
    fn threads_from_proc_stat() {
        let a = parse_threads(STAT_A);
        assert_eq!(
            a.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![0, 1, 8, 9]
        );
        assert_eq!(a[0].1.nice, 113);
        assert_eq!(a[0].1.idle, 52562211 + 31503);
        let loads = thread_loads(&a, &parse_threads(STAT_B));
        // Thread 0 sat idle; thread 1 was busy, nearly all of it at nice.
        let (_, busy0, _) = loads[0];
        let (_, busy1, nice1) = loads[1];
        assert!(busy0 < 2.0, "{busy0}");
        assert_eq!(busy1, 100.0);
        assert!((nice1 - 97.5).abs() < 0.1, "{nice1}");
        assert!(thread_loads(&[], &a).is_empty());
    }

    #[test]
    fn cpu_lists_and_cores() {
        assert_eq!(parse_cpu_list("1-7,9-15\n").len(), 14);
        assert_eq!(parse_cpu_list("0,8"), vec![0, 8]);
        assert_eq!(parse_cpu_list(""), Vec::<usize>::new());
        let threads: Vec<usize> = (0..16).collect();
        let cores = group_cores(&threads, |t| Some(format!("{},{}", t % 8, t % 8 + 8)));
        assert_eq!(cores.len(), 8);
        assert_eq!(cores[0], vec![0, 8]);
        assert_eq!(cores[3], vec![3, 11]);
        // No topology: each thread is its own core.
        assert_eq!(group_cores(&[0, 1], |_| None), vec![vec![0], vec![1]]);
    }

    #[test]
    fn cgroup_files() {
        // A Switchyard build's cgroup at idle weight.
        let s = parse_cpu_stat("usage_usec 1426345023\nuser_usec 1419771695\nsystem_usec 6573327\nnice_usec 1419129268\ncore_sched.force_idle_usec 0\nnr_periods 0\nnr_throttled 3\nthrottled_usec 0\nnr_bursts 0\nburst_usec 0\n").unwrap();
        assert_eq!(
            s,
            CgroupCpu {
                usage_usec: 1426345023,
                nice_usec: Some(1419129268),
                nr_throttled: 3
            }
        );
        assert!(parse_cpu_stat("").is_none());
        assert_eq!(parse_cpu_max("max 100000\n"), None);
        assert_eq!(parse_cpu_max("800000 100000\n"), Some(8.0));
    }

    #[test]
    fn pid_stat() {
        let st = parse_pid_stat("1020560 (waybar) S 752 1020560 1020560 0 -1 4194304 513084 9591338 28 40 209 278 7967 3342 20 0 23 0 52460535 1478680576 13749 18446744073709551615 94116879069184").unwrap();
        assert_eq!(
            st,
            PidStat {
                comm: "waybar".into(),
                ticks: 209 + 278,
                nice: 0
            }
        );
        let odd =
            parse_pid_stat("42 (tmux: server (1)) R 1 42 42 0 -1 0 0 0 0 0 1000 50 0 0 39 19 1 0")
                .unwrap();
        assert_eq!(
            (odd.comm.as_str(), odd.ticks, odd.nice),
            ("tmux: server (1)", 1050, 19)
        );
        assert!(parse_pid_stat("garbage").is_none());
    }

    fn part(name: &str, cores: f32, yields: bool) -> Part {
        Part {
            name: name.into(),
            detail: "app".into(),
            cores,
            yields,
            procs: 1,
            ..Default::default()
        }
    }

    #[test]
    fn merges_by_name_and_names_commands() {
        let mut build = part("Kitty", 13.0, false);
        build.commands.insert("rustc".into(), (1300, 14));
        build.commands.insert("cargo".into(), (20, 1));
        build.commands.insert("zsh".into(), (0, 0));
        let mut apps = merge(vec![
            build,
            part("Chrome", 0.5, false),
            part("chrome", 0.25, false),
            part("plos-origins build", 11.7, true),
        ]);
        apps.sort_by(|a, b| a.name.cmp(&b.name));
        let chrome = &apps[0];
        assert_eq!((chrome.cores, chrome.procs), (0.75, 2));
        assert!(chrome.commands.is_empty());
        let kitty = &apps[1];
        assert_eq!(
            kitty.commands,
            vec![
                Command {
                    name: "rustc".into(),
                    procs: 14
                },
                Command {
                    name: "cargo".into(),
                    procs: 1
                }
            ]
        );
        assert!(apps[2].yields);
        let only_self = busiest("Godot", HashMap::from([("godot".into(), (100, 1))]));
        assert!(only_self.is_empty());
    }

    #[test]
    fn the_list_holds_still() {
        let mut t = Tracker::default();
        let app = |name: &str, cores: f32| CpuApp {
            name: name.into(),
            cores,
            ..Default::default()
        };
        let step = Duration::from_secs(1);
        let out = t.settle(vec![app("Build", 8.0), app("Chrome", 1.0)], step);
        assert_eq!(out[0].name, "Build");
        // A second where Chrome spikes past the build does not reorder.
        let out = t.settle(vec![app("Build", 2.0), app("Chrome", 6.0)], step);
        assert_eq!(out[0].name, "Build");
        // The build ends: it stays a while as a dimmed shadow, decaying.
        let out = t.settle(vec![app("Chrome", 1.0)], step);
        let build = out.iter().find(|a| a.name == "Build").unwrap();
        assert!(build.gone && build.recent < 6.0);
        let mut out = vec![];
        for _ in 0..11 {
            out = t.settle(vec![app("Chrome", 1.0)], step);
        }
        assert!(out.iter().all(|a| a.name != "Build"));
        // Idle apps are left out.
        let out = t.settle(vec![app("Chrome", 1.0), app("Sleepy", 0.0)], step);
        assert!(out.iter().all(|a| a.name != "Sleepy"));
    }

    #[test]
    fn cgroup_first_attributes_and_falls_back() {
        let root = std::env::temp_dir().join(format!("rh-cg-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cg = root.join("cg");
        let proc_root = root.join("proc");
        let app_slice = cg.join("user.slice/user-1000.slice/user@1000.service/app.slice");
        let chrome = app_slice.join("app-chrome-123.scope");
        let build = app_slice.join("switchyard-exec_roundhouse_test-42-build.service");
        let idle = app_slice.join("app-idle-9.scope");
        let run = app_slice.join("run-u77.scope");
        // Nested child inside a classified cgroup must not be double-counted.
        let nested = chrome.join("sub.service");
        for d in [
            &chrome,
            &build,
            &idle,
            &run,
            &nested,
            &proc_root.join("555"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let stat = |u: u64, n: u64| format!("usage_usec {u}\nnice_usec {n}\nnr_throttled 0\n");
        std::fs::write(chrome.join("cpu.stat"), stat(100_000, 0)).unwrap();
        std::fs::write(nested.join("cpu.stat"), stat(9_000_000, 0)).unwrap();
        std::fs::write(build.join("cpu.stat"), stat(200_000, 200_000)).unwrap();
        std::fs::write(build.join("cpu.weight"), "1\n").unwrap();
        std::fs::write(idle.join("cpu.stat"), stat(50_000, 0)).unwrap();
        std::fs::write(run.join("cpu.stat"), stat(10_000, 0)).unwrap();
        std::fs::write(run.join("cgroup.procs"), "555\n").unwrap();
        std::fs::write(proc_root.join("555/comm"), "rustc\n").unwrap();

        let mut t = Tracker::default();
        assert_eq!(t.sample_cgroup_first_at(&cg, &proc_root, 1.0), Some(vec![]));

        // Simulate 1 s elapsed with Chrome using 1 core, Switchyard build 2 cores
        // (nice/idle), run scope 0.5 core, idle 0.
        t.prev_at = Some(Instant::now() - Duration::from_secs(1));
        std::fs::write(chrome.join("cpu.stat"), stat(1_100_000, 0)).unwrap();
        std::fs::write(build.join("cpu.stat"), stat(2_200_000, 2_200_000)).unwrap();
        std::fs::write(run.join("cpu.stat"), stat(510_000, 0)).unwrap();
        let apps = t
            .sample_cgroup_first_at(&cg, &proc_root, 3.6)
            .expect("should stay on cgroup-first path");
        assert_eq!(apps.len(), 3);
        assert_eq!(apps[0].name, "roundhouse build");
        assert!(apps[0].yields);
        assert!(apps[0].cores > 1.5 && apps[0].cores < 2.2);
        assert_eq!(apps[1].name, "Chrome");
        assert!(!apps[1].yields);
        assert!(apps[1].cores > 0.8 && apps[1].cores < 1.2);
        assert_eq!(apps[2].name, "Rustc");

        // Significant ungrouped CPU triggers fallback and preserves prev_groups.
        let prev_saved = t.prev_groups.clone();
        assert!(t.sample_cgroup_first_at(&cg, &proc_root, 4.0).is_none());
        assert_eq!(t.prev_groups, prev_saved);

        // Missing nice_usec (older kernel) triggers fallback.
        std::fs::write(chrome.join("cpu.stat"), "usage_usec 1200000\n").unwrap();
        assert!(t.sample_cgroup_first_at(&cg, &proc_root, 1.0).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
