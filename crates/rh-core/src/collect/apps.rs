//! Memory by app, not by process.
//!
//! Modern desktops start each app in its own systemd scope
//! (`app-com.google.Chrome-910.scope`), so the cgroup's own counter is the
//! honest answer: 38 Chrome processes read as one line, shared pages counted
//! once. Transient scopes (`systemd-run`, `lowprio`) show their memory cap.
//! Processes that share a session scope (launched straight from the
//! compositor or a terminal) fall back to grouping by name.

use super::{read, read_small, read_trim};
use crate::model::AppUsage;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Group {
    /// An app or service with its own cgroup.
    Cgroup {
        path: String,
        name: Option<String>,
        detail: &'static str,
    },
    /// Group by process name.
    Process,
}

/// Undoes systemd's unit-name escaping (`\x2d` is `-`).
fn unescape(s: &str) -> String {
    if !s.contains("\\x") {
        return crate::printable(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("\\x") {
        out.push_str(&rest[..i]);
        let hex = rest.get(i + 2..i + 4).unwrap_or("");
        match u8::from_str_radix(hex, 16) {
            Ok(b) => {
                out.push(b as char);
                rest = &rest[i + 4..];
            }
            Err(_) => {
                out.push_str("\\x");
                rest = &rest[i + 2..];
            }
        }
    }
    out.push_str(rest);
    crate::printable(&out)
}

/// An app's name as the lists show it: title case, except a Switchyard job,
/// which keeps its repo as written ("plos-origins build").
pub(crate) fn display_name(name: &str, detail: &str) -> String {
    if detail == "Switchyard" {
        name.to_string()
    } else {
        title(name)
    }
}

pub(crate) fn title(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => {
            let mut out = String::with_capacity(s.len());
            for u in f.to_uppercase() {
                out.push(u);
            }
            out.push_str(c.as_str());
            out
        }
        None => String::new(),
    }
}

/// The app a unit name stands for: `app-com.google.Chrome-910.scope` is
/// "Chrome", `app-Hyprland-kitty@a1.service` is "Kitty".
pub fn app_name(unit: &str) -> String {
    let u = unescape(unit);
    let mut s = u.strip_prefix("app-").unwrap_or(&u);
    for suffix in [".scope", ".service", ".slice"] {
        s = s.strip_suffix(suffix).unwrap_or(s);
    }
    if let Some(i) = s.find('@') {
        s = &s[..i];
    }
    // Trailing "-<pid>" or "-<random>" on scopes.
    if let Some(i) = s.rfind('-') {
        let tail = &s[i + 1..];
        if !tail.is_empty()
            && tail.chars().all(|c| c.is_ascii_hexdigit())
            && tail.chars().any(|c| c.is_ascii_digit())
        {
            s = &s[..i];
        }
    }
    // Launcher prefixes from uwsm and friends.
    for p in [
        "Hyprland-",
        "hyprland-",
        "niri-",
        "roadbed-",
        "sway-",
        "gnome-",
        "kde-",
        "flatpak-",
        "uwsm-",
    ] {
        if let Some(rest) = s.strip_prefix(p) {
            s = rest;
            break;
        }
    }
    // Reverse-DNS ids keep their last part.
    let name = if s.bytes().filter(|&b| b == b'.').count() >= 2 {
        s.rsplit_once('.').map_or(s, |(_, last)| last)
    } else {
        s
    };
    title(name)
}

/// A Switchyard job's unit, `switchyard-<task>-<run>[.<try>]-<phase>.service`,
/// read as its stable `(task-run, "repo phase")` pair. The task id has its
/// dots turned into underscores, and a `yard exec` task starts with `exec`.
/// A retry sent to another place appends `.<try>` to `<run>`; the key drops
/// that suffix so it stays the same across retries.
pub fn switchyard_job(unit: &str) -> Option<(String, String)> {
    let s = unit.strip_prefix("switchyard-")?.strip_suffix(".service")?;
    let mut it = s.rsplitn(3, '-');
    let (phase, run, task) = (it.next()?, it.next()?, it.next()?);
    let base_run = match run.split_once('.') {
        Some((base, attempt)) => {
            if base.is_empty()
                || attempt.is_empty()
                || !base.chars().all(|c| c.is_ascii_digit())
                || !attempt.chars().all(|c| c.is_ascii_digit())
            {
                return None;
            }
            base
        }
        None => {
            if run.is_empty() || !run.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            run
        }
    };
    if phase.is_empty() {
        return None;
    }
    let key = format!("{task}-{base_run}");
    let task = task.strip_prefix("exec_").unwrap_or(task);
    let repo = task.split('_').next().filter(|r| !r.is_empty())?;
    Some((key, format!("{repo} {phase}")))
}

/// A Switchyard job's unit, `switchyard-<task>-<run>-<phase>.service`, read
/// as its repo and phase: `switchyard-exec_plos-origins_dbgh-42-build.service`
/// is "plos-origins build".
pub fn switchyard_name(unit: &str) -> Option<String> {
    switchyard_job(unit).map(|(_, name)| name)
}

/// Zero-allocation frontier test matching [`classify`] (true when `cgroup` is
/// an app, service, container, scope, or Switchyard cgroup boundary).
pub(crate) fn is_cgroup_frontier(cgroup: &str) -> bool {
    let mut parts = cgroup.rsplit('/');
    let leaf = parts.next().unwrap_or("");
    let parent = parts.next().unwrap_or("");
    let unit = leaf.ends_with(".scope") || leaf.ends_with(".service");
    if switchyard_job(leaf).is_some() {
        return true;
    }
    if unit
        && !leaf.starts_with("app-")
        && !leaf.starts_with("run-")
        && parent.starts_with("app-")
        && parent.ends_with(".slice")
    {
        return true;
    }
    if leaf.starts_with("app-") && unit {
        return true;
    }
    if leaf.starts_with("run-") && unit {
        return true;
    }
    if (leaf.starts_with("docker-") && leaf.ends_with(".scope"))
        || parent == "docker"
        || (leaf.starts_with("cri-containerd-") && leaf.ends_with(".scope"))
    {
        return true;
    }
    leaf.ends_with(".service") && !leaf.starts_with("user@")
}

/// Decides how a process at this cgroup path is counted.
pub fn classify(cgroup: &str) -> Group {
    let mut parts = cgroup.rsplit('/');
    let leaf = parts.next().unwrap_or("");
    let parent = parts.next().unwrap_or("");
    let unit = leaf.ends_with(".scope") || leaf.ends_with(".service");
    if let Some(name) = switchyard_name(leaf) {
        return Group::Cgroup {
            path: cgroup.into(),
            name: Some(name),
            detail: "Switchyard",
        };
    }
    // A scope an app made for its own children (T3 Code's agents) takes the
    // app's slice's name.
    if unit
        && !leaf.starts_with("app-")
        && !leaf.starts_with("run-")
        && parent.starts_with("app-")
        && parent.ends_with(".slice")
    {
        return Group::Cgroup {
            path: cgroup.into(),
            name: Some(app_name(parent)),
            detail: "app",
        };
    }
    if leaf.starts_with("app-") && unit {
        return Group::Cgroup {
            path: cgroup.into(),
            name: Some(app_name(leaf)),
            detail: "app",
        };
    }
    if leaf.starts_with("run-") && (leaf.ends_with(".scope") || leaf.ends_with(".service")) {
        return Group::Cgroup {
            path: cgroup.into(),
            name: None,
            detail: "scope",
        };
    }
    // Docker and containerd containers group under one "Docker" row instead
    // of falling back to process names on container hosts like TrueNAS.
    if (leaf.starts_with("docker-") && leaf.ends_with(".scope"))
        || parent == "docker"
        || (leaf.starts_with("cri-containerd-") && leaf.ends_with(".scope"))
    {
        return Group::Cgroup {
            path: cgroup.into(),
            name: Some("Docker".into()),
            detail: "container",
        };
    }
    if leaf.ends_with(".service") && !leaf.starts_with("user@") {
        let n = leaf.trim_end_matches(".service");
        let n = n.split('@').next().unwrap_or(n);
        return Group::Cgroup {
            path: cgroup.into(),
            name: Some(unescape(n)),
            detail: "service",
        };
    }
    Group::Process
}

/// The app a process belongs to, named the way memory by app names it, so
/// the same app reads the same in every list.
pub fn name_of(pid: u32) -> Option<String> {
    let base = Path::new("/proc").join(pid.to_string());
    let cg = read(base.join("cgroup"))?;
    let named = cg
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .and_then(|path| match classify(path.trim()) {
            Group::Cgroup { name, .. } => name,
            Group::Process => None,
        });
    named
        .or_else(|| read_trim(base.join("comm")))
        .map(|n| title(&n))
}

fn cgroup_inactive_file(dir: &Path) -> u64 {
    let mut buf = [0u8; 2048];
    let owned;
    let slice: &[u8] = match std::fs::File::open(dir.join("memory.stat")).and_then(|mut f| {
        use std::io::Read;
        let n = f.read(&mut buf)?;
        Ok(n)
    }) {
        Ok(n) if n < buf.len() => &buf[..n],
        Ok(_) => {
            owned = std::fs::read(dir.join("memory.stat")).unwrap_or_default();
            &owned
        }
        Err(_) => return 0,
    };
    let start = if slice.starts_with(b"inactive_file ") {
        14
    } else if let Some(pos) = slice.windows(15).position(|w| w == b"\ninactive_file ") {
        pos + 15
    } else {
        return 0;
    };
    let rest = &slice[start..];
    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    std::str::from_utf8(&rest[..end])
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn page_size() -> u64 {
    #[cfg(unix)]
    {
        let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if p > 0 {
            return p as u64;
        }
    }
    4096
}

/// Interned cgroup metadata shared across all processes in that cgroup.
#[derive(Debug, Clone)]
pub struct CgroupEntry {
    pub path: String,
    pub group: Group,
    pub is_root: bool,
}

/// One process read in a single `/proc` walk (cgroup + stat + rss + comm).
#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: u32,
    pub cgroup_id: usize,
    pub ticks: u64,
    pub nice: i64,
    pub start_time: u64,
    pub rss_pages: u64,
    pub is_kthread: bool,
    pub comm: String,
}

/// Single-pass `/proc` table shared by memory, CPU, and network app attribution.
#[derive(Debug, Default)]
pub struct ProcTable {
    pub cgroups: Vec<CgroupEntry>,
    pub procs: Vec<ProcEntry>,
}

impl ProcTable {
    /// Looks up the app name for `pid` from this table (binary-searched, since
    /// `procs` is sorted by ascending `pid`) without opening `/proc/<pid>/cgroup`.
    pub fn app_name(&self, pid: u32) -> Option<String> {
        let idx = self.procs.binary_search_by_key(&pid, |p| p.pid).ok()?;
        let p = &self.procs[idx];
        let cg = &self.cgroups[p.cgroup_id];
        let raw = match &cg.group {
            Group::Cgroup { name: Some(n), .. } => return Some(title(n)),
            Group::Cgroup { name: None, .. } | Group::Process => &p.comm,
        };
        if raw.is_empty() {
            None
        } else {
            Some(title(raw))
        }
    }
}

/// Reads a single `/proc/<pid>/<file>` into a stack buffer with fallback.
fn read_proc_into<'a>(
    path: &str,
    buf: &'a mut [u8; 1024],
    overflow: &'a mut Vec<u8>,
) -> Option<&'a [u8]> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let n = f.read(buf).ok()?;
    if n < buf.len() {
        Some(&buf[..n])
    } else {
        overflow.clear();
        overflow.extend_from_slice(&buf[..n]);
        let _ = f.read_to_end(overflow);
        Some(overflow.as_slice())
    }
}

fn cgroup_v2_path(bytes: &[u8]) -> Option<&str> {
    for line in bytes.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"0::") {
            return std::str::from_utf8(rest).ok().map(str::trim);
        }
    }
    None
}

#[cfg(target_os = "linux")]
const PF_KTHREAD: u32 = 0x0020_0000;

/// Caches the `/sys/fs/cgroup` directory list (invalidated via `st_nlink` or
/// read failure) so open-drawer walks avoid opening `/proc/<pid>/cgroup` for
/// every process.
#[derive(Default)]
pub struct ProcWalker {
    #[cfg(target_os = "linux")]
    cgroups: Vec<(std::path::PathBuf, String)>,
    #[cfg(target_os = "linux")]
    dir_nlinks: Vec<(std::path::PathBuf, u64)>,
    #[cfg(target_os = "linux")]
    procs_buf: Vec<u8>,
}

#[cfg(target_os = "linux")]
fn walk_cg_dirs(
    dir: &mut std::path::PathBuf,
    rel: &mut String,
    dirs: &mut Vec<(std::path::PathBuf, String)>,
    nlinks: &mut Vec<(std::path::PathBuf, u64)>,
) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(m) = std::fs::metadata(&*dir) {
        nlinks.push((dir.clone(), m.nlink()));
    }
    dirs.push((dir.clone(), rel.clone()));
    let Ok(rd) = std::fs::read_dir(&*dir) else {
        return;
    };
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
        walk_cg_dirs(dir, rel, dirs, nlinks);
        dir.pop();
        rel.truncate(rel_len);
    }
}

#[cfg(target_os = "linux")]
enum ReadProcs {
    Ok,
    Empty,
    Rescan,
}

#[cfg(target_os = "linux")]
fn read_all_bytes(path: &std::path::Path, out: &mut Vec<u8>) -> ReadProcs {
    use std::io::Read;
    out.clear();
    let Ok(mut f) = std::fs::File::open(path) else {
        return ReadProcs::Rescan;
    };
    let mut tmp = [0u8; 4096];
    loop {
        match f.read(&mut tmp) {
            Ok(0) => return ReadProcs::Ok,
            Ok(n) => out.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == std::io::ErrorKind::Unsupported
                    || e.raw_os_error() == Some(libc::EOPNOTSUPP) =>
            {
                out.clear();
                return ReadProcs::Empty;
            }
            Err(_) => return ReadProcs::Rescan,
        }
    }
}

impl ProcWalker {
    pub fn walk(&mut self) -> ProcTable {
        #[cfg(target_os = "linux")]
        if let Some(table) = self.walk_cgroup_v2() {
            return table;
        }
        walk_full_proc()
    }

    #[cfg(target_os = "linux")]
    fn walk_cgroup_v2(&mut self) -> Option<ProcTable> {
        use std::os::unix::fs::MetadataExt;
        let root = std::path::Path::new("/sys/fs/cgroup");
        if !root.join("cgroup.procs").is_file() {
            return None;
        }
        for attempt in 0..2 {
            let need_scan = self.cgroups.is_empty()
                || attempt == 1
                || !self
                    .dir_nlinks
                    .iter()
                    .all(|(p, nl)| std::fs::metadata(p).is_ok_and(|m| m.nlink() == *nl));
            if need_scan {
                self.cgroups.clear();
                self.dir_nlinks.clear();
                let mut dir = root.to_path_buf();
                let mut rel = String::from("/");
                walk_cg_dirs(&mut dir, &mut rel, &mut self.cgroups, &mut self.dir_nlinks);
            }
            let mut table = ProcTable {
                cgroups: Vec::with_capacity(self.cgroups.len()),
                procs: Vec::with_capacity(512),
            };
            let mut cg_index: HashMap<String, usize> = HashMap::with_capacity(self.cgroups.len());
            let mut path_buf = String::with_capacity(40);
            let mut buf = [0u8; 1024];
            let mut overflow = Vec::new();
            let mut seen_pids = std::collections::HashSet::with_capacity(512);
            let mut failed = false;
            for (dir, rel) in &self.cgroups {
                let procs_path = dir.join("cgroup.procs");
                match read_all_bytes(&procs_path, &mut self.procs_buf) {
                    ReadProcs::Ok => {}
                    ReadProcs::Empty => continue,
                    ReadProcs::Rescan => {
                        failed = true;
                        break;
                    }
                }
                if self.procs_buf.is_empty() {
                    continue;
                }
                let is_root = rel == "/";
                let mut cg_id: Option<usize> = None;
                for line in self.procs_buf.split(|&b| b == b'\n') {
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(s) = std::str::from_utf8(line) else {
                        continue;
                    };
                    let Ok(pid) = s.trim().parse::<u32>() else {
                        continue;
                    };
                    if !seen_pids.insert(pid) {
                        continue;
                    }
                    let id = *cg_id.get_or_insert_with(|| {
                        let group = classify(rel);
                        let key = match &group {
                            Group::Cgroup { path, .. } => path.as_str(),
                            Group::Process => rel.as_str(),
                        };
                        if let Some(&id) = cg_index.get(key) {
                            return id;
                        }
                        let canon = key.to_string();
                        let id = table.cgroups.len();
                        table.cgroups.push(CgroupEntry {
                            path: canon.clone(),
                            group,
                            is_root,
                        });
                        cg_index.insert(canon, id);
                        id
                    });
                    path_buf.clear();
                    let _ = write!(&mut path_buf, "/proc/{pid}/stat");
                    let Some(stat_bytes) = read_proc_into(&path_buf, &mut buf, &mut overflow)
                    else {
                        continue;
                    };
                    let st = match std::str::from_utf8(stat_bytes) {
                        Ok(st_str) => super::cpu::parse_pid_stat_full(st_str),
                        Err(_) => {
                            let lossy = String::from_utf8_lossy(stat_bytes);
                            super::cpu::parse_pid_stat_full(&lossy)
                        }
                    };
                    let Some(st) = st else {
                        continue;
                    };
                    table.procs.push(ProcEntry {
                        pid,
                        cgroup_id: id,
                        ticks: st.ticks,
                        nice: st.nice,
                        start_time: st.start_time,
                        rss_pages: st.rss_pages,
                        is_kthread: st.flags & PF_KTHREAD != 0,
                        comm: st.comm,
                    });
                }
            }
            if failed {
                self.cgroups.clear();
                continue;
            }
            table.procs.sort_unstable_by_key(|p| p.pid);
            return Some(table);
        }
        None
    }
}

/// Unified single-pass `/proc` walk for open-drawer sampling: reads each
/// process's `cgroup` and `stat` (including RSS pages and `comm`) once and
/// classifies each unique cgroup only once.
pub fn walk_full() -> ProcTable {
    ProcWalker::default().walk()
}

fn walk_full_proc() -> ProcTable {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return ProcTable::default();
    };
    let mut pids: Vec<u32> = Vec::with_capacity(512);
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(s) = name.to_str() else { continue };
        if let Ok(pid) = s.parse::<u32>() {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    let mut table = ProcTable {
        cgroups: Vec::with_capacity(96),
        procs: Vec::with_capacity(pids.len()),
    };
    let mut cg_index: HashMap<String, usize> = HashMap::with_capacity(96);
    let mut path_buf = String::with_capacity(40);
    let mut buf = [0u8; 1024];
    let mut overflow = Vec::new();
    for pid in pids {
        path_buf.clear();
        let _ = write!(&mut path_buf, "/proc/{pid}/cgroup");
        let Some(cg_bytes) = read_proc_into(&path_buf, &mut buf, &mut overflow) else {
            continue;
        };
        let Some(cg_str) = cgroup_v2_path(cg_bytes) else {
            continue;
        };
        let cgroup_id = if let Some(&id) = cg_index.get(cg_str) {
            id
        } else {
            let group = classify(cg_str);
            let is_root = cg_str == "/";
            let key = match &group {
                Group::Cgroup { path, .. } => path.as_str(),
                Group::Process => cg_str,
            };
            if let Some(&id) = cg_index.get(key) {
                cg_index.insert(cg_str.to_string(), id);
                id
            } else {
                let canon = key.to_string();
                let id = table.cgroups.len();
                table.cgroups.push(CgroupEntry {
                    path: canon.clone(),
                    group,
                    is_root,
                });
                let insert_alias = cg_str != canon.as_str();
                cg_index.insert(canon, id);
                if insert_alias {
                    cg_index.insert(cg_str.to_string(), id);
                }
                id
            }
        };
        path_buf.clear();
        let _ = write!(&mut path_buf, "/proc/{pid}/stat");
        let Some(stat_bytes) = read_proc_into(&path_buf, &mut buf, &mut overflow) else {
            continue;
        };
        let Ok(stat_str) = std::str::from_utf8(stat_bytes) else {
            let lossy = String::from_utf8_lossy(stat_bytes);
            if let Some(st) = super::cpu::parse_pid_stat_full(&lossy) {
                #[cfg(target_os = "linux")]
                let is_kthread = st.flags & PF_KTHREAD != 0;
                #[cfg(not(target_os = "linux"))]
                let is_kthread = false;
                table.procs.push(ProcEntry {
                    pid,
                    cgroup_id,
                    ticks: st.ticks,
                    nice: st.nice,
                    start_time: st.start_time,
                    rss_pages: st.rss_pages,
                    is_kthread,
                    comm: st.comm,
                });
            }
            continue;
        };
        let Some(st) = super::cpu::parse_pid_stat_full(stat_str) else {
            continue;
        };
        #[cfg(target_os = "linux")]
        let is_kthread = st.flags & PF_KTHREAD != 0;
        #[cfg(not(target_os = "linux"))]
        let is_kthread = false;
        table.procs.push(ProcEntry {
            pid,
            cgroup_id,
            ticks: st.ticks,
            nice: st.nice,
            start_time: st.start_time,
            rss_pages: st.rss_pages,
            is_kthread,
            comm: st.comm,
        });
    }
    table
}

/// One process and the cgroup it runs in (`/proc/<pid>/cgroup`, the v2
/// line). Memory and CPU by app both start from this one walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub cgroup: String,
}

/// Every process we can see, by pid.
pub fn walk() -> Vec<Proc> {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return vec![];
    };
    let mut pids: Vec<u32> = Vec::with_capacity(512);
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(s) = name.to_str() else { continue };
        if let Ok(pid) = s.parse::<u32>() {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    let mut out = Vec::with_capacity(pids.len());
    let mut path_buf = String::with_capacity(40);
    let mut buf = [0u8; 1024];
    let mut overflow = Vec::new();
    for pid in pids {
        path_buf.clear();
        let _ = write!(&mut path_buf, "/proc/{pid}/cgroup");
        let Some(bytes) = read_proc_into(&path_buf, &mut buf, &mut overflow) else {
            continue;
        };
        if let Some(path) = cgroup_v2_path(bytes) {
            out.push(Proc {
                pid,
                cgroup: path.to_string(),
            });
        }
    }
    out
}

const MIN_APP_MEM: u64 = 16 << 20;

/// Exact two-phase memory attribution from a unified [`ProcTable`]: reads only
/// `memory.current` in phase 1, then reads `memory.stat` (and `memory.max` for
/// `scope` cgroups) only for merged apps whose upper bound is >= 16 MiB.
pub fn sample_table(table: &ProcTable, limit: usize) -> Vec<AppUsage> {
    let page = page_size();
    // cgroup_id -> (name, detail, procs)
    let mut cgroups: HashMap<usize, (Option<&str>, &'static str, usize)> = HashMap::new();
    // process comm -> (rss, procs)
    let mut by_name: HashMap<&str, (u64, usize)> = HashMap::new();
    for p in &table.procs {
        let cg = &table.cgroups[p.cgroup_id];
        match &cg.group {
            Group::Cgroup { name, detail, .. } => {
                let e = cgroups.entry(p.cgroup_id).or_insert((None, detail, 0));
                e.2 += 1;
                if e.0.is_none() {
                    e.0 = name
                        .as_deref()
                        .or_else(|| (!p.comm.is_empty()).then_some(p.comm.as_str()));
                }
            }
            Group::Process => {
                let rss = p.rss_pages * page;
                if rss == 0 || p.comm.is_empty() {
                    continue;
                }
                let e = by_name.entry(p.comm.as_str()).or_insert((0, 0));
                e.0 += rss;
                e.1 += 1;
            }
        }
    }
    sample_from_grouped(
        cgroups.into_iter().map(|(id, (name, detail, procs))| {
            (table.cgroups[id].path.as_str(), name, detail, procs)
        }),
        by_name.into_iter(),
        limit,
    )
}

fn sample_from_grouped<'a>(
    cgroups: impl Iterator<Item = (&'a str, Option<&'a str>, &'static str, usize)>,
    by_name: impl Iterator<Item = (&'a str, (u64, usize))>,
    limit: usize,
) -> Vec<AppUsage> {
    struct CgRaw<'a> {
        path: &'a str,
        detail: &'static str,
        current: u64,
    }
    struct Merged<'a> {
        usage: AppUsage,
        cgs: Vec<CgRaw<'a>>,
        rss: u64,
    }
    let mut small = [0u8; 32];
    let mut merged: HashMap<String, Merged<'a>> = HashMap::new();
    for (path, raw_name, detail, procs) in cgroups {
        let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
        let Some(current) = read_small(dir.join("memory.current"), &mut small)
            .and_then(|v| v.trim().parse::<u64>().ok())
        else {
            continue;
        };
        let name = display_name(raw_name.unwrap_or("unknown"), detail);
        let key = name.to_lowercase();
        let e = if let Some(m) = merged.get_mut(&key) {
            m
        } else {
            merged.entry(key).or_insert_with(|| Merged {
                usage: AppUsage {
                    name,
                    detail: detail.into(),
                    ..Default::default()
                },
                cgs: Vec::new(),
                rss: 0,
            })
        };
        e.usage.mem += current;
        e.usage.procs += procs;
        e.cgs.push(CgRaw {
            path,
            detail,
            current,
        });
    }
    for (comm, (rss, procs)) in by_name {
        let name = title(comm);
        let key = name.to_lowercase();
        let e = if let Some(m) = merged.get_mut(&key) {
            m
        } else {
            merged.entry(key).or_insert_with(|| Merged {
                usage: AppUsage {
                    name,
                    detail: "process".into(),
                    ..Default::default()
                },
                cgs: Vec::new(),
                rss: 0,
            })
        };
        e.usage.mem += rss;
        e.usage.procs += procs;
        e.rss += rss;
    }

    let mut out: Vec<AppUsage> = Vec::with_capacity(merged.len().min(limit * 2 + 4));
    for m in merged.into_values() {
        // Exact upper bound: working set = current - inactive_file <= current.
        if m.usage.mem < MIN_APP_MEM {
            continue;
        }
        let mut total = m.rss;
        let mut cap = None;
        for cg in m.cgs {
            let dir = Path::new("/sys/fs/cgroup").join(cg.path.trim_start_matches('/'));
            let inactive = cgroup_inactive_file(&dir);
            total += cg.current.saturating_sub(inactive);
            if cg.detail == "scope" {
                cap = read_small(dir.join("memory.max"), &mut small)
                    .and_then(|v| v.trim().parse::<u64>().ok());
            }
        }
        if total < MIN_APP_MEM {
            continue;
        }
        let mut a = m.usage;
        a.mem = total;
        a.cap = cap;
        if a.procs > 1 {
            a.detail = format!("{} procs", a.procs);
        }
        if a.cap.is_some() {
            a.detail = "lowprio scope".into();
        }
        out.push(a);
    }
    out.sort_by(|a, b| b.mem.cmp(&a.mem).then(a.name.cmp(&b.name)));
    out.truncate(limit);
    out
}

/// The `limit` largest apps by memory, ignoring anything under 16 MB.
pub fn sample(procs: &[Proc], limit: usize) -> Vec<AppUsage> {
    let page = page_size();
    let mut cgroups: HashMap<String, (Option<String>, &'static str, usize)> = HashMap::new();
    let mut by_name: HashMap<String, (u64, usize)> = HashMap::new();
    let mut path_buf = String::with_capacity(40);
    let mut buf = [0u8; 1024];
    let mut overflow = Vec::new();
    for p in procs {
        match classify(&p.cgroup) {
            Group::Cgroup { path, name, detail } => {
                let e = cgroups.entry(path).or_insert((None, detail, 0));
                e.2 += 1;
                if e.0.is_none() {
                    e.0 = name.or_else(|| {
                        path_buf.clear();
                        let _ = write!(&mut path_buf, "/proc/{}/comm", p.pid);
                        read_trim(&path_buf)
                    });
                }
            }
            Group::Process => {
                path_buf.clear();
                let _ = write!(&mut path_buf, "/proc/{}/stat", p.pid);
                let Some(bytes) = read_proc_into(&path_buf, &mut buf, &mut overflow) else {
                    continue;
                };
                let text = String::from_utf8_lossy(bytes);
                let Some(st) = super::cpu::parse_pid_stat_full(&text) else {
                    continue;
                };
                let rss = st.rss_pages * page;
                if rss == 0 || st.comm.is_empty() {
                    continue;
                }
                let e = by_name.entry(st.comm).or_insert((0, 0));
                e.0 += rss;
                e.1 += 1;
            }
        }
    }
    sample_from_grouped(
        cgroups
            .iter()
            .map(|(p, (n, d, procs))| (p.as_str(), n.as_deref(), *d, *procs)),
        by_name.iter().map(|(c, v)| (c.as_str(), *v)),
        limit,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names() {
        assert_eq!(app_name("app-com.google.Chrome-910.scope"), "Chrome");
        assert_eq!(app_name("app-slack-913.scope"), "Slack");
        assert_eq!(app_name("app-Hyprland-kitty@a1b2.service"), "Kitty");
        assert_eq!(app_name("app-roadbed-kitty@a1b2.service"), "Kitty");
        assert_eq!(app_name("app-dev.zed.Zed-4411.scope"), "Zed");
        assert_eq!(app_name("app-t3\\x2dcode-77.scope"), "T3-code");
    }

    #[test]
    fn classifies_cgroups() {
        let base = "/user.slice/user-1000.slice/user@1000.service";
        match classify(&format!("{base}/app.slice/app-slack-913.scope")) {
            Group::Cgroup { name, detail, .. } => {
                assert_eq!((name.as_deref(), detail), (Some("Slack"), "app"))
            }
            g => panic!("{g:?}"),
        }
        match classify(&format!("{base}/app.slice/run-u42.scope")) {
            Group::Cgroup { name, detail, .. } => assert_eq!((name, detail), (None, "scope")),
            g => panic!("{g:?}"),
        }
        match classify("/system.slice/docker.service") {
            Group::Cgroup { name, .. } => assert_eq!(name.as_deref(), Some("docker")),
            g => panic!("{g:?}"),
        }
        assert_eq!(
            classify("/user.slice/user-1000.slice/session-1.scope"),
            Group::Process
        );
        assert_eq!(classify(&format!("{base}/init.scope")), Group::Process);
    }

    #[test]
    fn names_switchyard_jobs_and_app_slices() {
        let base = "/user.slice/user-1000.slice/user@1000.service";
        // Real units from a desktop running Switchyard and T3 Code.
        match classify(&format!(
            "{base}/app.slice/switchyard-exec_plos-origins_plos-origins-dbgh-95987687109933018-build.service"
        )) {
            Group::Cgroup { name, detail, .. } => assert_eq!(
                (name.as_deref(), detail),
                (Some("plos-origins build"), "Switchyard")
            ),
            g => panic!("{g:?}"),
        }
        assert_eq!(
            switchyard_name("switchyard-exec_wt_run-sh-95987687109933025-build.service").as_deref(),
            Some("wt build")
        );
        assert_eq!(
            switchyard_name("switchyard-roundhouse_test-12-run.service").as_deref(),
            Some("roundhouse run")
        );
        // Switchyard's own services are plain services.
        assert_eq!(switchyard_name("switchyard-board.service"), None);
        assert_eq!(switchyard_job("switchyard-board.service"), None);
        // Two jobs in the same repo get distinct keys; phase changes keep the key.
        let (k1, n1) = switchyard_job(
            "switchyard-exec_picture-disc_picture-disc-batch-1798309635571428024-build.service",
        )
        .unwrap();
        let (k2, n2) = switchyard_job(
            "switchyard-exec_picture-disc_picture-disc-batch-2-1798269666999232655-build.service",
        )
        .unwrap();
        assert_ne!(k1, k2);
        assert_eq!(n1, "picture-disc build");
        assert_eq!(n2, "picture-disc build");
        let (kb, nb) = switchyard_job("switchyard-foo_bar-42-build.service").unwrap();
        let (kl, nl) = switchyard_job("switchyard-foo_bar-42-launch.service").unwrap();
        assert_eq!(kb, "foo_bar-42");
        assert_eq!(kb, kl);
        assert_eq!((nb.as_str(), nl.as_str()), ("foo build", "foo launch"));
        // Retried runs append `.<try>` to the run number and keep the base key.
        let (kr1, nr1) =
            switchyard_job("switchyard-exec_logbook_pre-push-1798269666999232218-build.service")
                .unwrap();
        let (kr2, nr2) =
            switchyard_job("switchyard-exec_logbook_pre-push-1798269666999232218.2-build.service")
                .unwrap();
        assert_eq!(kr1, kr2);
        assert_eq!(nr1, "logbook build");
        assert_eq!(nr2, "logbook build");
        assert_eq!(
            switchyard_job("switchyard-foo_bar-123.-build.service"),
            None
        );
        assert_eq!(switchyard_job("switchyard-foo_bar-.2-build.service"), None);
        assert_eq!(
            switchyard_job("switchyard-foo_bar-123.2.3-build.service"),
            None
        );
        match classify(&format!("{base}/app.slice/switchyard.service")) {
            Group::Cgroup { name, .. } => assert_eq!(name.as_deref(), Some("switchyard")),
            g => panic!("{g:?}"),
        }
        match classify(
            "/app-t3code-agents.slice/app-t3code-agents-54b24544d744.slice/t3code-claude-557cce02.scope",
        ) {
            Group::Cgroup { name, detail, .. } => {
                assert_eq!((name.as_deref(), detail), (Some("T3code-agents"), "app"))
            }
            g => panic!("{g:?}"),
        }
    }

    #[test]
    fn groups_docker_and_containerd_cgroups() {
        for cg in [
            "/system.slice/docker-0123456789abcdef0123456789abcdef.scope",
            "/docker/0123456789abcdef0123456789abcdef",
            "/kubepods.slice/cri-containerd-abcdef0123456789.scope",
        ] {
            match classify(cg) {
                Group::Cgroup { name, detail, .. } => {
                    assert_eq!(
                        (name.as_deref(), detail),
                        (Some("Docker"), "container"),
                        "{cg}"
                    );
                }
                g => panic!("{cg}: {g:?}"),
            }
        }
    }
}
