//! Memory by app, not by process.
//!
//! Modern desktops start each app in its own systemd scope
//! (`app-com.google.Chrome-910.scope`), so the cgroup's own counter is the
//! honest answer: 38 Chrome processes read as one line, shared pages counted
//! once. Transient scopes (`systemd-run`, `lowprio`) show their memory cap.
//! Processes that share a session scope (launched straight from the
//! compositor or a terminal) fall back to grouping by name.

use super::{read, read_trim};
use crate::model::AppUsage;
use std::collections::HashMap;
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
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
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
    let parts: Vec<&str> = s.split('.').collect();
    let name = if parts.len() >= 3 {
        parts[parts.len() - 1]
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

/// Working set of a cgroup: `memory.current` minus inactive page cache, the
/// number container runtimes use for the same question.
fn cgroup_mem(path: &str) -> Option<(u64, Option<u64>)> {
    let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
    let current: u64 = read_trim(dir.join("memory.current"))?.parse().ok()?;
    let inactive = read(dir.join("memory.stat"))
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("inactive_file ")
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
        })
        .unwrap_or(0);
    let cap = read_trim(dir.join("memory.max")).and_then(|v| v.parse::<u64>().ok());
    Some((current.saturating_sub(inactive), cap))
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
    let mut pids: Vec<u32> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse().ok())
        .collect();
    pids.sort_unstable();
    pids.into_iter()
        .filter_map(|pid| {
            let cg = read(Path::new("/proc").join(pid.to_string()).join("cgroup"))?;
            let path = cg.lines().find_map(|l| l.strip_prefix("0::"))?;
            Some(Proc {
                pid,
                cgroup: path.trim().to_string(),
            })
        })
        .collect()
}

/// The `limit` largest apps by memory, ignoring anything under 16 MB.
pub fn sample(procs: &[Proc], limit: usize) -> Vec<AppUsage> {
    let page = page_size();
    // cgroup path -> (name, detail, procs)
    let mut cgroups: HashMap<String, (Option<String>, &'static str, usize)> = HashMap::new();
    // process name -> (rss, procs)
    let mut by_name: HashMap<String, (u64, usize)> = HashMap::new();
    for p in procs {
        let base = Path::new("/proc").join(p.pid.to_string());
        match classify(&p.cgroup) {
            Group::Cgroup { path, name, detail } => {
                let e = cgroups.entry(path).or_insert((None, detail, 0));
                e.2 += 1;
                if e.0.is_none() {
                    e.0 = name.or_else(|| read_trim(base.join("comm")));
                }
            }
            Group::Process => {
                let rss = read(base.join("statm"))
                    .and_then(|s| {
                        s.split_whitespace()
                            .nth(1)
                            .and_then(|v| v.parse::<u64>().ok())
                    })
                    .unwrap_or(0)
                    * page;
                if rss == 0 {
                    continue; // kernel threads
                }
                let Some(comm) = read_trim(base.join("comm")) else {
                    continue;
                };
                let e = by_name.entry(comm).or_insert((0, 0));
                e.0 += rss;
                e.1 += 1;
            }
        }
    }

    // Keyed by lowercase name, so Chrome's scope and stray `chrome`
    // processes in the session scope add up to one line.
    let mut merged: HashMap<String, AppUsage> = HashMap::new();
    for (path, (name, detail, procs)) in cgroups {
        let Some((mem, cap)) = cgroup_mem(&path) else {
            continue;
        };
        let name = display_name(&name.unwrap_or_else(|| "unknown".into()), detail);
        let e = merged
            .entry(name.to_lowercase())
            .or_insert_with(|| AppUsage {
                name,
                detail: detail.into(),
                ..Default::default()
            });
        e.mem += mem;
        e.procs += procs;
        if detail == "scope" {
            e.cap = cap;
        }
    }
    for (comm, (rss, procs)) in by_name {
        let name = title(&comm);
        let e = merged
            .entry(name.to_lowercase())
            .or_insert_with(|| AppUsage {
                name,
                detail: "process".into(),
                ..Default::default()
            });
        e.mem += rss;
        e.procs += procs;
    }

    let mut out: Vec<AppUsage> = merged.into_values().filter(|a| a.mem >= 16 << 20).collect();
    for a in &mut out {
        if a.procs > 1 {
            a.detail = format!("{} procs", a.procs);
        }
        if a.cap.is_some() {
            a.detail = "lowprio scope".into();
        }
    }
    out.sort_by(|a, b| b.mem.cmp(&a.mem).then(a.name.cmp(&b.name)));
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names() {
        assert_eq!(app_name("app-com.google.Chrome-910.scope"), "Chrome");
        assert_eq!(app_name("app-slack-913.scope"), "Slack");
        assert_eq!(app_name("app-Hyprland-kitty@a1b2.service"), "Kitty");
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
