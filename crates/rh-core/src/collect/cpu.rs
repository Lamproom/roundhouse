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

use super::apps::{self, Group, Proc, ProcTable};
use super::{read_small, read_small_bytes, read_trim};
use crate::model::{Command, Core, CpuApp, ThreadLoad};
use std::collections::HashMap;
use std::fmt::Write as _;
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
    let mut out = Vec::new();
    let mut seen_cpu = false;
    for l in text.lines() {
        let Some(rest) = l.strip_prefix("cpu") else {
            if seen_cpu {
                break;
            }
            continue;
        };
        if rest.starts_with(' ') {
            seen_cpu = true;
            continue;
        }
        seen_cpu = true;
        let Some((id, vals)) = rest.split_once(' ') else {
            continue;
        };
        let Ok(id) = id.parse::<usize>() else {
            continue;
        };
        let mut nice = 0u64;
        let mut idle = 0u64;
        let mut total = 0u64;
        let mut count = 0usize;
        for tok in vals.split_whitespace() {
            let Ok(val) = tok.parse::<u64>() else {
                continue;
            };
            if count == 1 {
                nice = val;
            }
            if count == 3 || count == 4 {
                idle += val;
            }
            if count < 8 {
                total += val;
            }
            count += 1;
            if count >= 8 {
                break;
            }
        }
        if count >= 5 {
            out.push((id, ThreadTimes { nice, idle, total }));
        }
    }
    out
}

fn find_thread(list: &[(usize, ThreadTimes)], idx_hint: usize, id: usize) -> Option<ThreadTimes> {
    if let Some(&(i, t)) = list.get(idx_hint) {
        if i == id {
            return Some(t);
        }
    }
    list.binary_search_by_key(&id, |(i, _)| *i)
        .ok()
        .map(|i| list[i].1)
        .or_else(|| list.iter().find(|(i, _)| *i == id).map(|(_, t)| *t))
}

/// Percent busy and percent busy at nice, for each thread between two
/// samples.
pub fn thread_loads(
    prev: &[(usize, ThreadTimes)],
    cur: &[(usize, ThreadTimes)],
) -> Vec<(usize, f32, f32)> {
    cur.iter()
        .enumerate()
        .filter_map(|(idx, (id, c))| {
            let p = find_thread(prev, idx, *id)?;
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

/// Extended `/proc/<pid>/stat` fields including flags (field 9), starttime (field 22),
/// and RSS in pages (field 24).
pub(crate) struct PidStatFull {
    pub comm: String,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub flags: u32,
    pub ticks: u64,
    pub nice: i64,
    pub start_time: u64,
    pub rss_pages: u64,
}

pub(crate) fn parse_pid_stat_full(text: &str) -> Option<PidStatFull> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let comm = crate::printable(text.get(open + 1..close)?);
    let mut it = text.get(close + 1..)?.split_whitespace();
    // Field 3 (state) is index 0: flags=6, utime=11, stime=12, nice=16, starttime=19, rss=21.
    let flags: u32 = it.nth(6)?.parse().ok().unwrap_or(0);
    let utime: u64 = it.nth(4)?.parse().ok()?;
    let stime: u64 = it.next()?.parse().ok()?;
    let nice: i64 = it.nth(3)?.parse().ok()?;
    let start_time: u64 = it.nth(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let rss_pages: u64 = it.nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    Some(PidStatFull {
        comm,
        flags,
        ticks: utime + stime,
        nice,
        start_time,
        rss_pages,
    })
}

pub fn parse_pid_stat(text: &str) -> Option<PidStat> {
    let full = parse_pid_stat_full(text)?;
    Some(PidStat {
        comm: full.comm,
        ticks: full.ticks,
        nice: full.nice,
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
        if self.prev.is_empty() {
            self.prev = cur;
            return vec![];
        }
        let prev = std::mem::replace(&mut self.prev, cur);
        let cur = &self.prev;
        let out = self
            .layout
            .iter()
            .map(|(threads, fenced)| Core {
                threads: threads
                    .iter()
                    .map(|&t| {
                        let (busy, nice) = match (find_thread(&prev, t, t), find_thread(cur, t, t))
                        {
                            (Some(p), Some(c)) => {
                                let dt = c.total.saturating_sub(p.total);
                                if dt == 0 {
                                    (0.0, 0.0)
                                } else {
                                    let di = c.idle.saturating_sub(p.idle).min(dt);
                                    let dn = c.nice.saturating_sub(p.nice).min(dt - di);
                                    (
                                        (1.0 - di as f32 / dt as f32) * 100.0,
                                        dn as f32 / dt as f32 * 100.0,
                                    )
                                }
                            }
                            _ => (0.0, 0.0),
                        };
                        ThreadLoad { cpu: t, busy, nice }
                    })
                    .collect(),
                fenced: *fenced,
            })
            .collect();
        out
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
    fn add(&mut self, comm: &str, nice: i64, used: u64) {
        self.procs += 1;
        self.total += used;
        if nice >= 10 {
            self.nice += used;
        }
        if used > 0 {
            if let Some(e) = self.commands.get_mut(comm) {
                e.0 += used;
                e.1 += 1;
            } else {
                self.commands.insert(comm.to_string(), (used, 1));
            }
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
    gen: u64,
}

/// Minimum ungrouped CPU load (in cores) worth falling back to `/proc`.
const UNGROUPED_MIN_CORES: f32 = 0.5;

struct FoundCgroup {
    dir: PathBuf,
    path: String,
    stat: CgroupCpu,
}

fn read_cg_stat_cached(
    #[cfg(unix)] stat_fds: &mut HashMap<String, std::fs::File>,
    path: &str,
    dir: &Path,
    buf: &mut [u8; 512],
) -> Option<CgroupCpu> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        for attempt in 0..2 {
            let f = if let Some(f) = stat_fds.get(path) {
                f
            } else {
                let opened = std::fs::File::open(dir.join("cpu.stat")).ok()?;
                stat_fds.entry(path.to_string()).or_insert(opened)
            };
            if let Ok(n) = f.read_at(buf, 0) {
                if n > 0 {
                    if let Ok(s) = std::str::from_utf8(&buf[..n]) {
                        return parse_cpu_stat(s);
                    }
                }
            }
            stat_fds.remove(path);
            if attempt == 1 {
                return None;
            }
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        read_small(dir.join("cpu.stat"), buf).and_then(parse_cpu_stat)
    }
}

/// Walks cgroup v2 directories down to the first app, service, container,
/// scope, or Switchyard frontier so parent counters are never double-counted.
/// Returns `false` if any cgroup lacks `nice_usec` (early abort).
fn walk_cgroups(
    dir: &mut PathBuf,
    rel: &mut String,
    stat_buf: &mut [u8; 512],
    #[cfg(unix)] stat_fds: &mut HashMap<String, std::fs::File>,
    #[cfg(unix)] parent_nlinks: &mut Vec<(PathBuf, u64)>,
    out: &mut Vec<FoundCgroup>,
) -> bool {
    let Ok(rd) = std::fs::read_dir(&*dir) else {
        return true;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(m) = std::fs::metadata(&*dir) {
            parent_nlinks.push((dir.clone(), m.nlink()));
        }
    }
    let rel_len = rel.len();
    for e in rd.flatten() {
        if !e.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let fname = e.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if rel_len > 1 {
            rel.push('/');
        }
        rel.push_str(name_str);
        dir.push(name_str);
        if apps::is_cgroup_frontier(rel) {
            let stat = read_cg_stat_cached(
                #[cfg(unix)]
                stat_fds,
                rel,
                dir.as_path(),
                stat_buf,
            );
            if let Some(stat) = stat {
                if stat.nice_usec.is_none() {
                    dir.pop();
                    rel.truncate(rel_len);
                    return false;
                }
                out.push(FoundCgroup {
                    dir: dir.clone(),
                    path: rel.clone(),
                    stat,
                });
            }
        } else if !walk_cgroups(
            dir,
            rel,
            stat_buf,
            #[cfg(unix)]
            stat_fds,
            #[cfg(unix)]
            parent_nlinks,
            out,
        ) {
            dir.pop();
            rel.truncate(rel_len);
            return false;
        }
        dir.pop();
        rel.truncate(rel_len);
    }
    true
}

const META_TTL: Duration = Duration::from_secs(5);

#[cfg(unix)]
#[derive(Default)]
struct FrontierCache {
    frontiers: Vec<(String, PathBuf)>,
    parent_nlinks: Vec<(PathBuf, u64)>,
}

fn max_threads() -> f64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(64.0)
}

#[allow(clippy::too_many_arguments)]
fn pid_used(
    prev: Option<(u64, u64, Instant)>,
    start_time: u64,
    ticks: u64,
    now: Instant,
    secs: f64,
    tick: f64,
    now_boot_ticks: f64,
    max_interval_ticks: u64,
) -> u64 {
    if let Some((prev_start, prev_ticks, prev_at)) = prev {
        if prev_start == start_time {
            let raw = ticks.saturating_sub(prev_ticks);
            let dt = now.duration_since(prev_at).as_secs_f64().max(0.05);
            if dt <= secs * 1.5 {
                return raw;
            }
            // Scale over the true elapsed window when a tick ran late.
            return ((raw as f64) * (secs / dt)).round() as u64;
        }
    }
    if start_time > 0
        && now_boot_ticks >= start_time as f64
        && (now_boot_ticks - start_time as f64) <= (secs + 1.0) * tick
    {
        ticks.min(max_interval_ticks)
    } else {
        0
    }
}

fn cg_created_recently(dir: &Path, secs: f64) -> bool {
    std::fs::metadata(dir.join("cpu.stat"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|mt| std::time::SystemTime::now().duration_since(mt).ok())
        .is_some_and(|age| age.as_secs_f64() <= secs + 2.0)
}

/// What one sample needs from the last: each cgroup's and process's
/// counters, and each app's smoothed load.
#[derive(Default)]
pub struct Tracker {
    prev_at: Option<Instant>,
    prev_groups: HashMap<String, CgroupCpu>,
    prev_pids: HashMap<u32, (u64, u64, Instant)>,
    pids_fresh: bool,
    prev_was_cgroup_walk: bool,
    no_nice_usec: bool,
    ungrouped_hot: bool,
    #[cfg(unix)]
    stat_fds: HashMap<String, std::fs::File>,
    #[cfg(unix)]
    frontier_cache: FrontierCache,
    meta_cache: HashMap<String, (Instant, bool, Option<f32>)>,
    /// By lowercase name.
    seen: HashMap<String, Seen>,
    gen: u64,
}

impl Tracker {
    /// Drops cached cgroup file descriptors while the drawer is closed and CPU is cool.
    pub fn release_idle_fds(&mut self) {
        #[cfg(unix)]
        {
            self.stat_fds.clear();
            self.frontier_cache.frontiers.clear();
            self.frontier_cache.parent_nlinks.clear();
        }
    }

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
        if self.no_nice_usec {
            return None;
        }
        let now = Instant::now();
        let gap = self.prev_at.map(|t| now - t).filter(|g| *g <= STALE);
        if self.ungrouped_hot && gap.is_some() {
            return None;
        }
        self.ungrouped_hot = false;
        let mut found = Vec::with_capacity(self.prev_groups.len().max(64));
        let mut stat_buf = [0u8; 512];
        #[cfg(unix)]
        let mut used_cache = false;
        #[cfg(not(unix))]
        let used_cache = false;
        #[cfg(unix)]
        if cgroup_root == Path::new("/sys/fs/cgroup") && !self.frontier_cache.frontiers.is_empty() {
            use std::os::unix::fs::MetadataExt;
            let unchanged = self
                .frontier_cache
                .parent_nlinks
                .iter()
                .all(|(p, nl)| std::fs::metadata(p).is_ok_and(|m| m.nlink() == *nl));
            if unchanged {
                let mut all_ok = true;
                for (path, dir) in &self.frontier_cache.frontiers {
                    let Some(stat) =
                        read_cg_stat_cached(&mut self.stat_fds, path, dir, &mut stat_buf)
                    else {
                        all_ok = false;
                        break;
                    };
                    if stat.nice_usec.is_none() {
                        self.no_nice_usec = true;
                        return None;
                    }
                    found.push(FoundCgroup {
                        dir: dir.clone(),
                        path: path.clone(),
                        stat,
                    });
                }
                if all_ok {
                    used_cache = true;
                } else {
                    found.clear();
                }
            }
        }
        if !used_cache {
            let mut dir = cgroup_root.to_path_buf();
            let mut rel = String::from("/");
            #[cfg(unix)]
            let mut parent_nlinks = Vec::new();
            if !walk_cgroups(
                &mut dir,
                &mut rel,
                &mut stat_buf,
                #[cfg(unix)]
                &mut self.stat_fds,
                #[cfg(unix)]
                &mut parent_nlinks,
                &mut found,
            ) {
                self.no_nice_usec = true;
                return None;
            }
            #[cfg(unix)]
            if cgroup_root == Path::new("/sys/fs/cgroup") {
                self.frontier_cache.frontiers = found
                    .iter()
                    .map(|g| (g.path.clone(), g.dir.clone()))
                    .collect();
                self.frontier_cache.parent_nlinks = parent_nlinks;
            }
        }
        let secs = gap.map(|g| g.as_secs_f64()).unwrap_or(1.0).max(0.05);
        let max_interval_usec = ((secs + 1.0) * max_threads() * 1_000_000.0) as u64;
        let mut next = HashMap::with_capacity(found.len());
        let mut deltas: Vec<(FoundCgroup, u64, u64, f32)> = Vec::with_capacity(found.len());
        let mut grouped_cores = 0.0f32;
        for g in found {
            let prev = self.prev_groups.get(&g.path).copied();
            // Credit a newly seen cgroup only when the previous walk was also a
            // cgroup walk and its lifetime usage fits inside this interval.
            let (used, dnice) = if let Some(p) = prev {
                (
                    g.stat.usage_usec.saturating_sub(p.usage_usec),
                    g.stat
                        .nice_usec
                        .unwrap_or(0)
                        .saturating_sub(p.nice_usec.unwrap_or(0)),
                )
            } else if self.prev_was_cgroup_walk && g.stat.usage_usec <= max_interval_usec {
                (g.stat.usage_usec, g.stat.nice_usec.unwrap_or(0))
            } else {
                (0, 0)
            };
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
            self.prev_was_cgroup_walk = true;
            self.seen.clear();
            return Some(vec![]);
        }
        let ungrouped = (total_busy_cores - grouped_cores).max(0.0);
        if ungrouped >= UNGROUPED_MIN_CORES && ungrouped * 2.0 >= ungrouped + grouped_cores {
            self.ungrouped_hot = true;
            return None;
        }
        let mut parts = Vec::new();
        let mut tiny = [0u8; 32];
        for (g, used, dnice, cores) in deltas {
            if used == 0 {
                continue;
            }
            let Group::Cgroup { name, detail, .. } = apps::classify(&g.path) else {
                continue;
            };
            let (idle_weight, _cap) = self.read_cg_meta(&g.path, &g.dir, &mut tiny);
            let mostly_nice = dnice.saturating_mul(2) > used;
            let raw_name = name.or_else(|| {
                let pid = read_small(g.dir.join("cgroup.procs"), &mut tiny)?
                    .lines()
                    .find_map(|l| l.trim().parse::<u32>().ok())?;
                read_trim(proc_root.join(pid.to_string()).join("comm"))
            });
            parts.push(Part {
                name: apps::display_name(raw_name.as_deref().unwrap_or("scope"), detail),
                detail: detail.into(),
                cores,
                yields: idle_weight || mostly_nice,
                ..Default::default()
            });
        }
        self.prev_at = Some(now);
        #[cfg(unix)]
        self.stat_fds.retain(|k, _| next.contains_key(k));
        self.meta_cache.retain(|k, _| next.contains_key(k));
        self.prev_groups = next;
        self.prev_pids.clear();
        self.pids_fresh = false;
        self.prev_was_cgroup_walk = true;
        Some(self.settle(merge(parts), gap.unwrap_or_default()))
    }

    fn read_cg_meta(&mut self, path: &str, dir: &Path, tiny: &mut [u8; 32]) -> (bool, Option<f32>) {
        if let Some(&(at, iw, cap)) = self.meta_cache.get(path) {
            if at.elapsed() < META_TTL {
                return (iw, cap);
            }
        }
        let iw = read_small(dir.join("cpu.weight"), tiny).is_some_and(|s| s.trim() == "1")
            || read_small(dir.join("cpu.idle"), tiny).is_some_and(|s| s.trim() == "1");
        let cap = read_small(dir.join("cpu.max"), tiny).and_then(parse_cpu_max);
        self.meta_cache
            .insert(path.to_string(), (Instant::now(), iw, cap));
        (iw, cap)
    }

    fn finish_cgroups(
        &mut self,
        groups: HashMap<String, Ticks>,
        by_name: HashMap<String, Ticks>,
        gap: Option<Duration>,
        secs: f64,
        tick: f64,
        pids_fresh: bool,
    ) -> Vec<CpuApp> {
        let mut stat_buf = [0u8; 512];
        let mut tiny = [0u8; 32];
        let mut next = HashMap::with_capacity(groups.len());
        if gap.is_none() {
            for (path, _) in groups {
                let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
                if let Some(stat) = read_cg_stat_cached(
                    #[cfg(unix)]
                    &mut self.stat_fds,
                    &path,
                    &dir,
                    &mut stat_buf,
                ) {
                    next.insert(path, stat);
                }
            }
            #[cfg(unix)]
            self.stat_fds.retain(|k, _| next.contains_key(k));
            self.meta_cache.retain(|k, _| next.contains_key(k));
            self.prev_groups = next;
            self.prev_was_cgroup_walk = false;
            self.seen.clear();
            return vec![];
        }

        // Phase 1: read only `cpu.stat` for every cgroup.
        struct CgEval {
            path: String,
            dir: PathBuf,
            t: Ticks,
            stat: CgroupCpu,
            prev: Option<CgroupCpu>,
            used: u64,
            capped: bool,
            display: String,
            lower: String,
        }
        let prev_groups_live = !self.prev_was_cgroup_walk && !self.prev_groups.is_empty();
        let max_interval_usec = ((secs + 1.0) * max_threads() * 1_000_000.0) as u64;
        let mut evals: Vec<CgEval> = Vec::with_capacity(groups.len());
        let mut active_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (path, t) in groups {
            let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
            let Some(stat) = read_cg_stat_cached(
                #[cfg(unix)]
                &mut self.stat_fds,
                &path,
                &dir,
                &mut stat_buf,
            ) else {
                continue;
            };
            let prev = self.prev_groups.get(&path).copied();
            next.insert(path.clone(), stat);
            // Credit a cgroup absent from `prev_groups` only if it was just
            // created during this interval and fits within the core bound.
            let used = match prev {
                Some(p) => stat.usage_usec.saturating_sub(p.usage_usec),
                None if prev_groups_live
                    && stat.usage_usec <= max_interval_usec
                    && cg_created_recently(&dir, secs) =>
                {
                    stat.usage_usec
                }
                None => 0,
            };
            let capped = prev.is_some_and(|p| stat.nr_throttled > p.nr_throttled);
            let display = apps::display_name(t.name.as_deref().unwrap_or("unknown"), t.detail);
            let lower = display.to_lowercase();
            if used > 0 || capped {
                active_names.insert(lower.clone());
            }
            evals.push(CgEval {
                path,
                dir,
                t,
                stat,
                prev,
                used,
                capped,
                display,
                lower,
            });
        }
        #[cfg(unix)]
        self.stat_fds.retain(|k, _| next.contains_key(k));
        self.meta_cache.retain(|k, _| next.contains_key(k));
        self.prev_groups = next;
        self.prev_was_cgroup_walk = false;

        let mut parts: Vec<Part> = Vec::with_capacity(evals.len() + by_name.len());
        let mut grouped_cores = 0.0f32;
        for ev in evals {
            let interesting = ev.used > 0
                || ev.capped
                || self.seen.get(&ev.lower).is_some_and(|s| s.recent >= QUIET)
                || active_names.contains(&ev.lower);
            let (idle_weight, waiting, cap) = if interesting {
                let (iw, c) = self.read_cg_meta(&ev.path, &ev.dir, &mut tiny);
                let w = read_small(ev.dir.join("cpu.pressure"), &mut stat_buf)
                    .and_then(super::procfs::parse_psi)
                    .map(|p| p.some10)
                    .filter(|w| *w >= WAITING);
                (iw, w, c)
            } else {
                (false, None, None)
            };
            let mostly_nice = if pids_fresh {
                ev.t.mostly_nice()
            } else {
                ev.stat
                    .nice_usec
                    .zip(ev.prev.and_then(|p| p.nice_usec))
                    .is_some_and(|(cur, old)| {
                        let dnice = cur.saturating_sub(old);
                        ev.used > 0 && dnice.saturating_mul(2) > ev.used
                    })
            };
            let cores = (ev.used as f64 / 1e6 / secs) as f32;
            grouped_cores += cores;
            // Always push the Part even when 0 cores so `settle()` seeds
            // `self.seen` for idle cgroups identically to HEAD.
            parts.push(Part {
                name: ev.display,
                detail: ev.t.detail.into(),
                cores,
                yields: idle_weight || mostly_nice,
                cap,
                capped: ev.capped,
                waiting,
                procs: ev.t.procs,
                commands: ev.t.commands,
            });
        }

        let mut ungrouped_cores = 0.0f32;
        for (_, t) in by_name {
            let cores = (t.total as f64 / tick / secs) as f32;
            ungrouped_cores += cores;
            let yields = t.mostly_nice();
            parts.push(Part {
                name: t.name.unwrap_or_default(),
                detail: t.detail.into(),
                cores,
                yields,
                procs: t.procs,
                commands: t.commands,
                ..Default::default()
            });
        }
        if pids_fresh {
            self.ungrouped_hot =
                ungrouped_cores >= UNGROUPED_MIN_CORES && ungrouped_cores >= grouped_cores;
        }
        self.settle(merge(parts), gap.unwrap_or_default())
    }

    /// Fast open-drawer path consuming a unified [`ProcTable`] with zero extra
    /// `/proc/<pid>/stat` reads or duplicate `apps::classify` calls.
    pub fn sample_table(&mut self, table: &ProcTable) -> Vec<CpuApp> {
        let now = Instant::now();
        let gap = self.prev_at.map(|t| now - t).filter(|g| *g <= STALE);
        let pids_fresh = self.pids_fresh && gap.is_some();
        self.prev_at = Some(now);
        let secs = gap.map(|g| g.as_secs_f64()).unwrap_or(1.0).max(0.05);
        let tick = clock_ticks();
        let now_boot_ticks = super::uptime_secs() * tick;
        let max_interval_ticks = ((secs + 1.0) * max_threads() * tick) as u64;

        let mut groups: HashMap<usize, Ticks> = HashMap::with_capacity(table.cgroups.len());
        let mut by_name: HashMap<String, Ticks> = HashMap::new();
        let mut pids = HashMap::with_capacity(table.procs.len());
        for p in &table.procs {
            let used = if pids_fresh {
                pid_used(
                    self.prev_pids.get(&p.pid).copied(),
                    p.start_time,
                    p.ticks,
                    now,
                    secs,
                    tick,
                    now_boot_ticks,
                    max_interval_ticks,
                )
            } else {
                0
            };
            pids.insert(p.pid, (p.start_time, p.ticks, now));
            if gap.is_none() {
                if let Group::Cgroup { .. } = &table.cgroups[p.cgroup_id].group {
                    groups.entry(p.cgroup_id).or_default();
                }
                continue;
            }
            let cg = &table.cgroups[p.cgroup_id];
            match &cg.group {
                Group::Cgroup { name, detail, .. } => {
                    let e = groups.entry(p.cgroup_id).or_default();
                    if e.name.is_none() {
                        e.name = name.clone().or_else(|| Some(p.comm.clone()));
                        e.detail = detail;
                    }
                    e.add(&p.comm, p.nice, used);
                }
                Group::Process => {
                    let (key, detail) = if cg.is_root {
                        ("Kernel".to_string(), "threads")
                    } else {
                        (apps::title(&p.comm), "process")
                    };
                    let lk = key.to_lowercase();
                    let e = if let Some(e) = by_name.get_mut(&lk) {
                        e
                    } else {
                        by_name.entry(lk).or_default()
                    };
                    if e.name.is_none() {
                        e.name = Some(key);
                        e.detail = detail;
                    }
                    e.add(&p.comm, p.nice, used);
                }
            }
        }
        self.prev_pids = pids;
        self.pids_fresh = true;
        let path_groups = groups
            .into_iter()
            .map(|(id, t)| (table.cgroups[id].path.clone(), t))
            .collect();
        self.finish_cgroups(path_groups, by_name, gap, secs, tick, pids_fresh)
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
        let now_boot_ticks = super::uptime_secs() * tick;
        let max_interval_ticks = ((secs + 1.0) * max_threads() * tick) as u64;

        let mut groups: HashMap<String, Ticks> = HashMap::new();
        let mut by_name: HashMap<String, Ticks> = HashMap::new();
        let mut pids = HashMap::with_capacity(procs.len());
        let mut path_buf = String::with_capacity(40);
        let mut stat_buf = [0u8; 512];
        for p in procs {
            path_buf.clear();
            let _ = write!(&mut path_buf, "/proc/{}/stat", p.pid);
            let Some(bytes) = read_small_bytes(&path_buf, &mut stat_buf) else {
                continue;
            };
            let st = match std::str::from_utf8(bytes) {
                Ok(s) => parse_pid_stat_full(s),
                Err(_) => {
                    let lossy = String::from_utf8_lossy(bytes);
                    parse_pid_stat_full(&lossy)
                }
            };
            let Some(st) = st else {
                continue;
            };
            let used = if pids_fresh {
                pid_used(
                    self.prev_pids.get(&p.pid).copied(),
                    st.start_time,
                    st.ticks,
                    now,
                    secs,
                    tick,
                    now_boot_ticks,
                    max_interval_ticks,
                )
            } else {
                0
            };
            pids.insert(p.pid, (st.start_time, st.ticks, now));
            match apps::classify(&p.cgroup) {
                Group::Cgroup { path, name, detail } => {
                    let e = groups.entry(path).or_default();
                    if e.name.is_none() {
                        e.name = name.or_else(|| Some(st.comm.clone()));
                        e.detail = detail;
                    }
                    e.add(&st.comm, st.nice, used);
                }
                Group::Process => {
                    if gap.is_none() {
                        continue;
                    }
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
                    e.add(&st.comm, st.nice, used);
                }
            }
        }
        self.prev_pids = pids;
        self.pids_fresh = true;
        self.finish_cgroups(groups, by_name, gap, secs, tick, pids_fresh)
    }

    /// Smooths each app's load, keeps apps whose cgroup went away as
    /// shadows for a while, and orders the list by the smoothed load.
    fn settle(&mut self, mut list: Vec<CpuApp>, step: Duration) -> Vec<CpuApp> {
        self.gen = self.gen.wrapping_add(1);
        let gen = self.gen;
        let alpha = (1.0 - (-step.as_secs_f64() / SMOOTH).exp()) as f32;
        for a in &mut list {
            let key = a.name.to_lowercase();
            let e = if let Some(e) = self.seen.get_mut(&key) {
                e
            } else {
                self.seen.entry(key).or_insert_with(|| Seen {
                    name: a.name.clone(),
                    detail: a.detail.clone(),
                    recent: a.cores,
                    gone_for: Duration::ZERO,
                    gen,
                })
            };
            e.recent += alpha * (a.cores - e.recent);
            e.gone_for = Duration::ZERO;
            e.detail.clone_from(&a.detail);
            e.gen = gen;
            a.recent = e.recent;
        }
        self.seen.retain(|_, e| {
            if e.gen == gen {
                return true;
            }
            e.gone_for += step;
            e.recent *= 1.0 - alpha;
            e.gone_for <= LINGER
        });
        for e in self.seen.values() {
            if e.gen != gen && e.recent >= QUIET {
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
    let mut merged: HashMap<String, Merged> = HashMap::with_capacity(parts.len());
    for p in parts {
        let key = p.name.to_lowercase();
        let e = if let Some(e) = merged.get_mut(&key) {
            e
        } else {
            merged.entry(key).or_insert((
                CpuApp {
                    name: p.name,
                    detail: p.detail,
                    ..Default::default()
                },
                0.0,
                HashMap::new(),
            ))
        };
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
        if commands.is_empty() {
            *commands = p.commands;
        } else {
            for (c, (t, n)) in p.commands {
                let entry = commands.entry(c).or_default();
                entry.0 += t;
                entry.1 += n;
            }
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

    #[cfg(target_os = "linux")]
    #[test]
    fn sample_returns_current_process() {
        let me = std::process::id();
        let read_self_ticks = || {
            let text = std::fs::read_to_string(format!("/proc/{me}/stat")).ok()?;
            parse_pid_stat_full(&text).map(|s| s.ticks)
        };
        let proc_me = apps::Proc {
            pid: me,
            cgroup: String::new(),
        };
        let mut t = Tracker::default();
        let _ = t.sample(std::slice::from_ref(&proc_me));
        let start_ticks = read_self_ticks().unwrap_or(0);
        let need = (clock_ticks() * 0.02).ceil().max(2.0) as u64;
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut acc = 0u64;
        while Instant::now() < deadline {
            for i in 0..50_000u64 {
                acc = acc.wrapping_add(std::hint::black_box(i).wrapping_mul(31));
            }
            if read_self_ticks().is_some_and(|tk| tk >= start_ticks + need) {
                break;
            }
        }
        std::hint::black_box(acc);
        t.prev_at = Some(Instant::now() - Duration::from_secs(1));
        let apps = t.sample(std::slice::from_ref(&proc_me));
        assert!(!apps.is_empty(), "Tracker::sample returned no apps");
        assert!(
            apps.iter().all(|a| a.cores < 1000.0),
            "implausible core count: {apps:?}"
        );
    }

    #[test]
    fn new_cgroup_does_not_spike_lifetime_cpu() {
        let root = std::env::temp_dir().join(format!("rh-cg-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cg = root.join("cg");
        let proc_root = root.join("proc");
        let app_slice = cg.join("user.slice/user-1000.slice/user@1000.service/app.slice");
        let old_app = app_slice.join("app-old-1.scope");
        let new_app = app_slice.join("app-new-2.scope");
        std::fs::create_dir_all(&old_app).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();
        let stat = |u: u64, n: u64| format!("usage_usec {u}\nnice_usec {n}\nnr_throttled 0\n");
        std::fs::write(old_app.join("cpu.stat"), stat(1_000_000, 0)).unwrap();

        let mut t = Tracker::default();
        assert_eq!(t.sample_cgroup_first_at(&cg, &proc_root, 0.0), Some(vec![]));
        std::fs::create_dir_all(&new_app).unwrap();
        std::fs::write(new_app.join("cpu.stat"), stat(50_000_000_000, 0)).unwrap();
        std::fs::write(old_app.join("cpu.stat"), stat(1_500_000, 0)).unwrap();
        t.prev_at = Some(Instant::now() - Duration::from_secs(1));
        let apps = t.sample_cgroup_first_at(&cg, &proc_root, 0.0).unwrap();
        assert!(
            apps.iter().all(|a| a.name != "New" || a.cores < 0.01),
            "new cgroup spiked lifetime CPU: {apps:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kernel_thread_reports_live_row_every_tick_without_spiking() {
        let root_cg = apps::CgroupEntry {
            path: "/".into(),
            group: Group::Process,
            is_root: true,
        };
        let make_proc = |pid: u32, ticks: u64, start_time: u64| apps::ProcEntry {
            pid,
            cgroup_id: 0,
            ticks,
            nice: 0,
            start_time,
            rss_pages: 0,
            is_kthread: true,
            comm: "kworker/0:1".into(),
        };
        let mut t = Tracker::default();
        // Tick 0: baseline kernel thread with large lifetime CPU.
        let _ = t.sample_table(&ProcTable {
            cgroups: vec![root_cg.clone()],
            procs: vec![make_proc(900_001, 100_000, 10)],
        });
        // Ticks 1..4: 10 ticks/s (0.1 cores) must produce a live Kernel row every tick.
        for i in 1..=4u64 {
            t.prev_at = Some(Instant::now() - Duration::from_secs(1));
            let apps = t.sample_table(&ProcTable {
                cgroups: vec![root_cg.clone()],
                procs: vec![make_proc(900_001, 100_000 + i * 10, 10)],
            });
            let kernel = apps
                .iter()
                .find(|a| a.name == "Kernel")
                .expect("expected live Kernel row");
            assert!(!kernel.gone, "Kernel row marked gone on tick {i}");
            assert!(
                kernel.cores > 0.05 && kernel.cores < 0.2,
                "unexpected Kernel cores on tick {i}: {kernel:?}"
            );
        }

        // Pre-existing kthread absent from prev_pids must baseline at 0 cores.
        t.prev_at = Some(Instant::now() - Duration::from_secs(1));
        let apps2 = t.sample_table(&ProcTable {
            cgroups: vec![root_cg],
            procs: vec![make_proc(900_002, 500_000, 10)],
        });
        assert!(
            apps2.iter().all(|a| a.name != "Kernel" || a.cores < 0.01),
            "pre-existing unseen kthread spiked CPU: {apps2:?}"
        );
    }
}
