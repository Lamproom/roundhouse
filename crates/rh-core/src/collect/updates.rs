//! Updates: what the last `rh updates check` found, less what has been
//! installed since, and whether the machine waits for a reboot. Files only:
//! pacman's database is a directory per installed package, named after its
//! version.

use crate::model::{Reboot, RunState, Update, UpdateRun, Updates, Upgrade};
use crate::updates::{log_time, sort_one, Checked};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// As much of pacman.log as holds the last upgrade, scriptlets and all.
const LOG_TAIL: u64 = 2 << 20;
const LOG_TAIL_FIRST: u64 = 64 << 10;
const LOG_TAIL_MID: u64 = 256 << 10;
const REBOOT_TTL: Duration = Duration::from_secs(30);
const MERGE_EVERY: Duration = Duration::from_secs(5);

/// Where the loader finds NVIDIA's management library. Its link names the
/// driver version on disk.
const NVML: [&str; 3] = [
    "usr/lib/libnvidia-ml.so.1",
    "usr/lib64/libnvidia-ml.so.1",
    "usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
];

/// Reads updates, and reads again only what changed on disk.
pub struct Reader {
    file: PathBuf,
    db_dir: PathBuf,
    log_file: PathBuf,
    modules_dir: PathBuf,
    nvidia_ver_file: PathBuf,
    nvml_links: [PathBuf; 3],
    /// When the check's file and pacman's database last changed.
    file_seen: Option<SystemTime>,
    db_seen: Option<SystemTime>,
    has_seen: bool,
    log_seen: Option<SystemTime>,
    checked: Checked,
    pending: Vec<Update>,
    orphans: Vec<String>,
    /// Full security state (with `unknown_versions` pruned out for `Snapshot`).
    security: crate::security::Checked,
    news_cache: Vec<crate::model::News>,
    news_since: Option<f64>,
    news_file_seen: Option<SystemTime>,
    merge_cache: Vec<String>,
    merge_at: Option<Instant>,
    merge_file_seen: Option<SystemTime>,
    merge_db_seen: Option<SystemTime>,
    reboot_cache: Option<Reboot>,
    reboot_kernel: String,
    reboot_modules_seen: Option<SystemTime>,
    reboot_db_seen: Option<SystemTime>,
    reboot_at: Option<Instant>,
    last: Option<Upgrade>,
    run_file: PathBuf,
    run_seen: Option<SystemTime>,
    run_alive: Option<(u32, u64)>,
    run: Option<UpdateRun>,
}

impl Default for Reader {
    fn default() -> Reader {
        let mut r = Reader::at("/".into(), crate::paths::updates_file());
        r.run_file = crate::paths::run_file();
        r
    }
}

fn changed(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn secs(t: SystemTime) -> f64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

impl Reader {
    fn at(root: PathBuf, file: PathBuf) -> Reader {
        let run_file = root.join("update-run.json");
        let db_dir = root.join("var/lib/pacman/local");
        let log_file = root.join("var/log/pacman.log");
        let modules_dir = root.join("usr/lib/modules");
        let nvidia_ver_file = root.join("sys/module/nvidia/version");
        let nvml_links = [root.join(NVML[0]), root.join(NVML[1]), root.join(NVML[2])];
        Reader {
            file,
            db_dir,
            log_file,
            modules_dir,
            nvidia_ver_file,
            nvml_links,
            file_seen: None,
            db_seen: None,
            has_seen: false,
            log_seen: None,
            checked: Checked::default(),
            pending: vec![],
            orphans: vec![],
            security: crate::security::Checked::default(),
            news_cache: vec![],
            news_since: None,
            news_file_seen: None,
            merge_cache: vec![],
            merge_at: None,
            merge_file_seen: None,
            merge_db_seen: None,
            reboot_cache: None,
            reboot_kernel: String::new(),
            reboot_modules_seen: None,
            reboot_db_seen: None,
            reboot_at: None,
            last: None,
            run_file,
            run_seen: None,
            run_alive: None,
            run: None,
        }
    }

    /// The update run, read again when its file changed. A live run whose
    /// watcher is gone was cut short: its window closed.
    fn run(&mut self) -> Option<UpdateRun> {
        let at = changed(&self.run_file);
        if at != self.run_seen {
            self.run_seen = at;
            self.run = super::read(&self.run_file).and_then(|t| serde_json::from_str(&t).ok());
        }
        let r = self.run.as_mut()?;
        if r.state.live() {
            if alive(r.pid, r.pid_start) {
                self.run_alive = Some((r.pid, r.pid_start));
            } else {
                let saw_alive = self.run_alive == Some((r.pid, r.pid_start));
                self.run_alive = None;
                r.state = RunState::Stopped;
                r.ended = if saw_alive {
                    crate::now()
                } else {
                    at.map_or(0.0, secs)
                };
                r.asks.clear();
                r.waiting_since = 0.0;
            }
        } else {
            self.run_alive = None;
        }
        Some(r.clone())
    }

    /// `deep` fills in everything; otherwise only reboot, the running update
    /// and security fixes, which is all the lamp needs.
    pub fn sample(&mut self, kernel: &str, deep: bool) -> Updates {
        let db_at = changed(&self.db_dir);
        let supported = db_at.is_some();
        let modules_at = changed(&self.modules_dir);
        let reboot_stale = self.reboot_at.is_none_or(|t| t.elapsed() >= REBOOT_TTL)
            || self.reboot_kernel != kernel
            || self.reboot_modules_seen != modules_at
            || self.reboot_db_seen != db_at;
        if reboot_stale {
            self.reboot_cache = self.reboot(kernel);
            self.reboot_kernel.clear();
            self.reboot_kernel.push_str(kernel);
            self.reboot_modules_seen = modules_at;
            self.reboot_db_seen = db_at;
            self.reboot_at = Some(Instant::now());
        }
        let reboot = self.reboot_cache.clone();
        let run = self.run();
        let file_at = if supported { changed(&self.file) } else { None };
        let file_changed = !self.has_seen || file_at != self.file_seen;
        let db_changed = !self.has_seen || db_at != self.db_seen;
        if supported && (file_changed || db_changed) {
            if file_changed {
                self.checked = super::read(&self.file)
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default();
                self.file_seen = file_at;
            }
            self.db_seen = db_at;
            self.has_seen = true;
            let kernels = self.kernels();
            let c = &self.checked;
            let mut db_entry = self.db_dir.clone();
            let mut pkg_name = String::with_capacity(64);
            self.pending = c
                .repo
                .iter()
                .map(|p| (p, false))
                .chain(c.aur.iter().map(|p| (p, true)))
                // Gone from the database: updated or removed since the check.
                .filter(|(p, _)| {
                    pkg_name.clear();
                    pkg_name.push_str(&p.name);
                    pkg_name.push('-');
                    pkg_name.push_str(&p.old);
                    db_entry.push(&pkg_name);
                    let exists = db_entry.is_dir();
                    db_entry.pop();
                    exists
                })
                .map(|(p, aur)| sort_one(p, aur, &kernels))
                .collect();
            self.orphans = if c.orphans.is_empty() {
                vec![]
            } else {
                let installed: HashSet<String> = std::fs::read_dir(&self.db_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().into_string().ok()?;
                        let (base, _) = name.rsplit_once('-')?;
                        let (pkg, _) = base.rsplit_once('-')?;
                        Some(pkg.to_string())
                    })
                    .collect();
                c.orphans
                    .iter()
                    .filter(|o| installed.contains(o.as_str()))
                    .cloned()
                    .collect()
            };
            let pending_map: HashMap<&str, (&str, &str)> = self
                .pending
                .iter()
                .map(|u| (u.name.as_str(), (u.old.as_str(), u.new.as_str())))
                .collect();
            let mut sec = self.checked.security.clone();
            sec.packages.retain(|f| {
                pending_map.get(f.name.as_str()) == Some(&(f.old.as_str(), f.new.as_str()))
            });
            sec.unknown.retain(|n| {
                pending_map.get(n.as_str()).is_some_and(|&(o, nw)| {
                    sec.unknown_versions
                        .get(n)
                        .is_some_and(|(so, snw)| so == o && snw == nw)
                })
            });
            sec.unknown_versions.clear();
            sec.deb_sig = None;
            sec.kev_sig = None;
            sec.assessed_by = None;
            let mut covered: HashSet<&str> =
                HashSet::with_capacity(sec.packages.len() + sec.unknown.len());
            for f in &sec.packages {
                covered.insert(f.name.as_str());
            }
            for n in &sec.unknown {
                covered.insert(n.as_str());
            }
            sec.unchecked.clear();
            if sec.at > 0.0 {
                let mut seen_unchecked: HashSet<&str> = HashSet::new();
                for u in &self.pending {
                    if crate::security::upstream_cow(&u.old)
                        == crate::security::upstream_cow(&u.new)
                    {
                        continue;
                    }
                    let name = u.name.as_str();
                    if !covered.contains(name) && seen_unchecked.insert(name) {
                        sec.unchecked.push(u.name.clone());
                    }
                }
            }
            self.security = sec;
        }
        if !deep {
            return Updates {
                supported,
                reboot,
                run,
                security: self.security.clone(),
                ..Default::default()
            };
        }
        let at = changed(&self.log_file);
        if at != self.log_seen {
            self.log_seen = at;
            self.last = find_last_upgrade(&self.log_file);
        }
        let since = self.last.as_ref().map_or(0.0, |l| l.at);
        if self.news_since != Some(since) || self.news_file_seen != self.file_seen {
            self.news_cache = self
                .checked
                .news
                .iter()
                .filter(|n| n.at > since)
                .cloned()
                .collect();
            self.news_since = Some(since);
            self.news_file_seen = self.file_seen;
        }
        if self.merge_at.is_none_or(|t| t.elapsed() >= MERGE_EVERY)
            || self.merge_file_seen != self.file_seen
            || self.merge_db_seen != self.db_seen
        {
            self.merge_cache = self
                .checked
                .merge
                .iter()
                .filter(|p| Path::new(p).symlink_metadata().is_ok())
                .cloned()
                .collect();
            self.merge_at = Some(Instant::now());
            self.merge_file_seen = self.file_seen;
            self.merge_db_seen = self.db_seen;
        }
        Updates {
            supported,
            checked: self.checked.at,
            errors: self.checked.errors.clone(),
            pending: self.pending.clone(),
            news: self.news_cache.clone(),
            merge: self.merge_cache.clone(),
            last: self.last.clone(),
            reboot,
            run,
            security: self.security.clone(),
            firmware: self.checked.firmware.clone(),
            orphans: self.orphans.clone(),
        }
    }

    /// Installed kernels: each one's modules say which package they are from.
    fn kernels(&self) -> Vec<String> {
        let dir = std::fs::read_dir(&self.modules_dir);
        dir.into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| super::read_trim(e.path().join("pkgbase")))
            .collect()
    }

    /// The running kernel's modules are gone while another kernel has its
    /// own, or the NVIDIA driver in the kernel is not the one on disk.
    fn reboot(&self, kernel: &str) -> Option<Reboot> {
        if kernel.is_empty() {
            return None;
        }
        if !self.modules_dir.join(kernel).join("kernel").is_dir() {
            let newest = std::fs::read_dir(&self.modules_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().join("kernel").is_dir())
                .filter_map(|e| Some((changed(&e.path())?, e.file_name())))
                .max();
            // None at all: a kernel without modules, or a container.
            if let Some((_, name)) = newest {
                let installed = crate::printable(&name.to_string_lossy());
                let short = |v: &str| v.split('-').next().unwrap_or(v).to_string();
                let (a, b) = (short(kernel), short(&installed));
                let (running, installed) = if a == b {
                    (kernel.to_string(), installed)
                } else {
                    (a, b)
                };
                return Some(Reboot {
                    what: "kernel".into(),
                    running,
                    installed,
                    since: changed(&self.modules_dir).map(secs).unwrap_or_default(),
                });
            }
        }
        let mut buf = [0u8; 64];
        let running = super::read_small(&self.nvidia_ver_file, &mut buf)
            .map(|s| crate::printable(s.trim()))
            .filter(|s| !s.is_empty())?;
        let (link, target) = self
            .nvml_links
            .iter()
            .filter_map(|p| std::fs::read_link(p).ok().map(|t| (p, t)))
            .next()?;
        let installed = target
            .file_name()?
            .to_str()?
            .strip_prefix("libnvidia-ml.so.")?
            .to_string();
        (installed != running).then(|| Reboot {
            what: "nvidia".into(),
            running,
            installed,
            since: unpacked(link),
        })
    }
}

/// When a file was put on this disk; packages keep the build's time as the
/// modification time.
#[cfg(unix)]
fn unpacked(p: &Path) -> f64 {
    use std::os::unix::fs::MetadataExt;
    p.symlink_metadata()
        .map(|m| m.ctime() as f64)
        .unwrap_or_default()
}

#[cfg(not(unix))]
fn unpacked(_: &Path) -> f64 {
    0.0
}

/// A process's start time in clock ticks since boot (`/proc/<pid>/stat`
/// field 22).
pub fn start_ticks(pid: u32) -> Option<u64> {
    let mut buf = [0u8; 512];
    let bytes = super::read_small_bytes(format!("/proc/{pid}/stat"), &mut buf)?;
    // The name may hold spaces, parentheses, or invalid UTF-8; fields follow the last ')'.
    let close = bytes.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(&bytes[close + 1..]).ok()?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The process still runs and is the same one.
fn alive(pid: u32, start: u64) -> bool {
    pid != 0 && start_ticks(pid).is_some_and(|s| start == 0 || s == start)
}

/// Reads the tail progressively (64 KiB -> 256 KiB -> 2 MiB) so normal
/// upgrades avoid copying 2-4 MiB of `pacman.log` on every write.
fn find_last_upgrade(p: &Path) -> Option<Upgrade> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let len = f.metadata().ok()?.len();
    for max in [LOG_TAIL_FIRST, LOG_TAIL_MID, LOG_TAIL] {
        let start = len.saturating_sub(max);
        let to_read = (len - start) as usize;
        let mut b = Vec::with_capacity(to_read);
        f.seek(SeekFrom::Start(start)).ok()?;
        f.by_ref().take(max).read_to_end(&mut b).ok()?;
        let s = match String::from_utf8(b) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        };
        if let Some(u) = last_upgrade(&s) {
            return Some(u);
        }
        if start == 0 {
            return None;
        }
    }
    None
}

/// The last full system upgrade that installed something, from pacman.log.
fn last_upgrade(log: &str) -> Option<Upgrade> {
    let (mut last, mut open, mut n) = (None, false, 0);
    for l in log.lines() {
        let tag = if l.len() > 27 && l.as_bytes().get(25) == Some(&b']') {
            &l[27..]
        } else {
            l
        };
        if !tag.starts_with("[PACMAN] ")
            && !tag.starts_with("[ALPM] ")
            && !l.contains("] [PACMAN] ")
            && !l.contains("] [ALPM] ")
        {
            continue;
        }
        if l.contains("] [PACMAN] starting full system upgrade") {
            (open, n) = (true, 0);
        } else if l.contains("] [PACMAN] Running ") {
            // Another command: the upgrade before it had nothing to do.
            open = false;
        } else if open && l.contains("] [ALPM] upgraded ") {
            n += 1;
        } else if open && l.contains("] [ALPM] transaction completed") {
            open = false;
            if let Some(at) = log_time(l) {
                last = Some(Upgrade { at, packages: n });
            }
        }
    }
    last
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::model::{News, UpdateGroup};
    use crate::updates::Pending;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Tree {
            let d = std::env::temp_dir().join(format!("rh-upd-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Tree(d)
        }
        fn dir(&self, p: &str) {
            std::fs::create_dir_all(self.0.join(p)).unwrap();
        }
        fn file(&self, p: &str, text: &str) {
            let p = self.0.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let before = changed(&p);
            std::fs::write(&p, text).unwrap();
            // The reader goes by mtime, and a filesystem with coarse
            // timestamps (a container on hoarfrost) can give two quick
            // writes the same one: move it on, as a later write would.
            if let Some(before) = before {
                if changed(&p).is_some_and(|now| now <= before) {
                    let f = std::fs::File::options().write(true).open(&p).unwrap();
                    f.set_modified(before + std::time::Duration::from_millis(10))
                        .unwrap();
                }
            }
        }
        fn rm(&self, p: &str) {
            std::fs::remove_dir_all(self.0.join(p)).unwrap();
        }
        fn reader(&self) -> Reader {
            Reader::at(self.0.clone(), self.0.join("updates.json"))
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_reboot_is_due_once_the_running_kernel_lost_its_modules() {
        let t = Tree::new("kernel");
        let run = "7.3.8-arch1-1";
        // No modules anywhere: a container, or a kernel built without them.
        assert_eq!(t.reader().sample(run, false).reboot, None);
        t.dir("usr/lib/modules/7.3.8-arch1-1/kernel");
        assert_eq!(t.reader().sample(run, false).reboot, None);
        // A second kernel beside the running one asks for nothing.
        t.dir("usr/lib/modules/6.18.1-1-lts/kernel");
        assert_eq!(t.reader().sample(run, false).reboot, None);
        t.rm("usr/lib/modules/6.18.1-1-lts");
        // The upgrade: the old modules go (what DKMS left may stay).
        t.rm("usr/lib/modules/7.3.8-arch1-1/kernel");
        t.dir("usr/lib/modules/7.3.9-arch1-1/kernel");
        let r = t.reader().sample(run, false).reboot.unwrap();
        assert_eq!(
            (r.running.as_str(), r.installed.as_str()),
            ("7.3.8", "7.3.9")
        );
        assert!(r.since > 0.0);
        // Only the package release moved: say it in full.
        let r = t.reader().sample("7.3.9-arch1-2", false).reboot.unwrap();
        assert_eq!(r.installed, "7.3.9-arch1-1");
    }

    #[test]
    fn a_reboot_is_due_once_the_nvidia_driver_moved() {
        let t = Tree::new("nvidia");
        t.dir("usr/lib/modules/7.3.8-arch1-1/kernel");
        t.file("sys/module/nvidia/version", "620.73.04\n");
        assert_eq!(t.reader().sample("7.3.8-arch1-1", false).reboot, None);
        let link = t.0.join("usr/lib/libnvidia-ml.so.1");
        std::os::unix::fs::symlink("libnvidia-ml.so.620.73.04", &link).unwrap();
        assert_eq!(t.reader().sample("7.3.8-arch1-1", false).reboot, None);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("libnvidia-ml.so.620.85.02", &link).unwrap();
        let r = t.reader().sample("7.3.8-arch1-1", false).reboot.unwrap();
        assert_eq!(r.what, "nvidia");
        assert_eq!(r.installed, "620.85.02");
    }

    #[test]
    fn a_run_whose_window_closed_reads_as_stopped() {
        let t = Tree::new("run");
        let mut r = t.reader();
        assert_eq!(r.sample("", false).run, None);
        let me = std::process::id();
        let live = UpdateRun {
            state: RunState::Waiting,
            pid: me,
            pid_start: start_ticks(me).unwrap(),
            asks: "Proceed? [Y/n]".into(),
            ..Default::default()
        };
        t.file("update-run.json", &serde_json::to_string(&live).unwrap());
        assert_eq!(r.sample("", false).run.unwrap().state, RunState::Waiting);
        // The same pid, started at another time: a reused pid.
        let reused = UpdateRun {
            pid_start: live.pid_start + 1,
            ..live.clone()
        };
        t.file("update-run.json", &serde_json::to_string(&reused).unwrap());
        let got = r.sample("", true).run.unwrap();
        assert_eq!(got.state, RunState::Stopped);
        assert!(got.ended > 0.0);
        // An ended run stays as it ended.
        let done = UpdateRun {
            state: RunState::Failed,
            pid: 0,
            ..live.clone()
        };
        t.file("update-run.json", &serde_json::to_string(&done).unwrap());
        assert_eq!(r.sample("", false).run.unwrap().state, RunState::Failed);
        // A fresh reader seeing a dead live record uses its mtime, not now().
        let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let dead = UpdateRun {
            pid_start: live.pid_start + 1,
            ..live
        };
        t.file("update-run.json", &serde_json::to_string(&dead).unwrap());
        std::fs::File::options()
            .write(true)
            .open(t.0.join("update-run.json"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let got = t.reader().sample("", false).run.unwrap();
        assert_eq!(got.state, RunState::Stopped);
        assert_eq!(got.ended, 1_700_000_000.0);
    }

    #[test]
    fn what_was_installed_since_the_check_leaves_the_list() {
        let t = Tree::new("pending");
        let p = |name: &str, old: &str, new: &str| Pending {
            name: name.into(),
            old: old.into(),
            new: new.into(),
        };
        let pacnew = t.0.join("etc/pacman.conf.pacnew");
        t.file("etc/pacman.conf.pacnew", "");
        let c = Checked {
            at: 5.0,
            repo: vec![
                p("linux", "7.3.8.arch1-1", "7.3.9.arch1-1"),
                p("xkb", "1:3.0-2", "1:3.0-3"),
            ],
            aur: vec![p("chrome", "159-1", "160-1")],
            news: vec![
                News {
                    at: 1_797_471_935.0 + 60.0,
                    ..Default::default()
                },
                News::default(),
            ],
            merge: vec![pacnew.display().to_string(), "/nonexistent.pacnew".into()],
            firmware: vec![],
            orphans: vec![],
            errors: vec![],
            security: crate::security::Checked {
                at: 5.0,
                packages: vec![
                    crate::security::Fixes {
                        name: "linux".into(),
                        old: "7.3.8.arch1-1".into(),
                        new: "7.3.9.arch1-1".into(),
                        fixes: 257,
                        ..Default::default()
                    },
                    crate::security::Fixes {
                        name: "chrome".into(),
                        old: "159-1".into(),
                        new: "160-1".into(),
                        fixes: 1,
                        exploited: vec![crate::security::Exploited {
                            cve: "CVE-2026-9999".into(),
                            added: "2026-12-20".into(),
                            what: "Test exploit".into(),
                        }],
                        ..Default::default()
                    },
                ],
                unknown: vec!["xkb".into()],
                unknown_versions: [(
                    "xkb".to_string(),
                    ("1:3.0-2".to_string(), "1:3.0-3".to_string()),
                )]
                .into_iter()
                .collect(),
                unchecked: vec![],
                ..Default::default()
            },
        };
        t.file("updates.json", &serde_json::to_string(&c).unwrap());
        t.file("usr/lib/modules/7.3.8-arch1-1/pkgbase", "linux\n");
        for d in ["linux-7.3.8.arch1-1", "xkb-1:3.0-2", "chrome-159-1"] {
            t.dir(&format!("var/lib/pacman/local/{d}"));
        }
        t.file(
            "var/log/pacman.log",
            "[2026-12-16T19:45:34-0600] [PACMAN] starting full system upgrade
[2026-12-16T19:45:34-0600] [ALPM] transaction started
[2026-12-16T19:45:35-0600] [ALPM] upgraded linux (7.3.7.arch1-1 -> 7.3.8.arch1-1)
[2026-12-16T19:45:35-0600] [ALPM] installed foo (1-1)
[2026-12-16T19:45:35-0600] [ALPM] transaction completed
[2026-12-17T10:00:00-0600] [PACMAN] starting full system upgrade
[2026-12-17T10:00:09-0600] [PACMAN] Running 'pacman -S fwupd'
[2026-12-17T10:00:10-0600] [ALPM] transaction completed
",
        );
        let mut r = t.reader();
        let u = r.sample("7.3.8-arch1-1", true);
        assert!(u.supported);
        assert_eq!(u.pending.len(), 3);
        assert_eq!(u.count(UpdateGroup::Boot), 1);
        assert!(u.pending[2].aur);
        // The upgrade on the 17th had nothing to do.
        assert_eq!(
            u.last,
            Some(Upgrade {
                at: 1_797_471_935.0,
                packages: 1
            })
        );
        assert_eq!(u.news.len(), 1);
        assert_eq!(u.merge.len(), 1);
        // pacman replaces the old version's directory; the next sample
        // notices without another check.
        t.rm("var/lib/pacman/local/linux-7.3.8.arch1-1");
        r.has_seen = false;
        assert_eq!(r.sample("7.3.8-arch1-1", true).pending.len(), 2);
        // A closed drawer gets only the lamp's part, including security fixes.
        let closed = r.sample("7.3.8-arch1-1", false);
        assert!(closed.pending.is_empty());
        assert_eq!(closed.security.packages.len(), 1);
        assert_eq!(closed.security.packages[0].name, "chrome");
        assert_eq!(
            closed.security.packages[0].exploited[0].cve,
            "CVE-2026-9999"
        );
        // Removing the vulnerable package drops its security alert immediately.
        t.rm("var/lib/pacman/local/chrome-159-1");
        r.has_seen = false;
        assert!(r
            .sample("7.3.8-arch1-1", false)
            .security
            .packages
            .is_empty());
    }

    #[test]
    fn stale_security_assessment_does_not_false_alarm_or_hide_new_updates() {
        let t = Tree::new("sec-stale");
        let p = |name: &str, old: &str, new: &str| Pending {
            name: name.into(),
            old: old.into(),
            new: new.into(),
        };
        let c = Checked {
            at: 10.0,
            repo: vec![p("chrome", "160-1", "161-1"), p("curl", "8.11-1", "8.12-1")],
            security: crate::security::Checked {
                at: 5.0,
                // Old result for chrome 159->160 must not fire for 160->161.
                packages: vec![crate::security::Fixes {
                    name: "chrome".into(),
                    old: "159-1".into(),
                    new: "160-1".into(),
                    fixes: 1,
                    exploited: vec![crate::security::Exploited {
                        cve: "CVE-2026-9999".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                unknown: vec!["curl".into()],
                unknown_versions: [(
                    "curl".to_string(),
                    ("8.10-1".to_string(), "8.11-1".to_string()),
                )]
                .into_iter()
                .collect(),
                unchecked: vec![],
                ..Default::default()
            },
            ..Default::default()
        };
        t.file("updates.json", &serde_json::to_string(&c).unwrap());
        t.dir("var/lib/pacman/local/chrome-160-1");
        t.dir("var/lib/pacman/local/curl-8.11-1");
        let mut r = t.reader();
        let u = r.sample("", false);
        assert!(u.security.packages.is_empty());
        assert!(u.security.unknown.is_empty());
        assert!(u.security.unknown_versions.is_empty());
        assert_eq!(u.security.unchecked, vec!["chrome", "curl"]);
    }
}
