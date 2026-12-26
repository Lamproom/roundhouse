//! Updates: what the last `rh updates check` found, less what has been
//! installed since, and whether the machine waits for a reboot. Files only:
//! pacman's database is a directory per installed package, named after its
//! version.

use crate::model::{Reboot, RunState, Update, UpdateRun, Updates, Upgrade};
use crate::updates::{log_time, sort_one, Checked};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// As much of pacman.log as holds the last upgrade, scriptlets and all.
const LOG_TAIL: u64 = 2 << 20;

/// Where the loader finds NVIDIA's management library. Its link names the
/// driver version on disk.
const NVML: [&str; 3] = [
    "usr/lib/libnvidia-ml.so.1",
    "usr/lib64/libnvidia-ml.so.1",
    "usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
];

/// Reads updates, and reads again only what changed on disk.
pub struct Reader {
    root: PathBuf,
    file: PathBuf,
    /// When the check's file and pacman's database last changed.
    seen: Option<[Option<SystemTime>; 2]>,
    log_seen: Option<SystemTime>,
    checked: Checked,
    pending: Vec<Update>,
    security: crate::security::Checked,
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
        Reader {
            root,
            file,
            seen: None,
            log_seen: None,
            checked: Checked::default(),
            pending: vec![],
            security: crate::security::Checked::default(),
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
        let reboot = self.reboot(kernel);
        let run = self.run();
        let db = self.root.join("var/lib/pacman/local");
        let db_at = changed(&db);
        let supported = db_at.is_some();
        let now = [changed(&self.file), db_at];
        if supported && self.seen != Some(now) {
            self.seen = Some(now);
            self.checked = super::read(&self.file)
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            let kernels = self.kernels();
            let c = &self.checked;
            self.pending = c
                .repo
                .iter()
                .map(|p| (p, false))
                .chain(c.aur.iter().map(|p| (p, true)))
                // Gone from the database: updated or removed since the check.
                .filter(|(p, _)| db.join(format!("{}-{}", p.name, p.old)).is_dir())
                .map(|(p, aur)| sort_one(p, aur, &kernels))
                .collect();
            let mut sec = self.checked.security.clone();
            sec.packages.retain(|f| {
                self.pending
                    .iter()
                    .any(|u| u.name == f.name && u.old == f.old && u.new == f.new)
            });
            sec.unknown.retain(|n| {
                self.pending.iter().any(|u| {
                    u.name == *n
                        && sec
                            .unknown_versions
                            .get(n)
                            .is_some_and(|(o, nw)| *o == u.old && *nw == u.new)
                })
            });
            sec.unknown_versions
                .retain(|k, _| sec.unknown.iter().any(|n| n == k));
            sec.unchecked.clear();
            if sec.at > 0.0 {
                for u in &self.pending {
                    if crate::security::upstream(&u.old) == crate::security::upstream(&u.new) {
                        continue;
                    }
                    let covered = sec.packages.iter().any(|f| f.name == u.name)
                        || sec.unknown.iter().any(|n| n == &u.name);
                    if !covered && !sec.unchecked.iter().any(|n| n == &u.name) {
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
        let log = self.root.join("var/log/pacman.log");
        let at = changed(&log);
        if at != self.log_seen {
            self.log_seen = at;
            self.last = tail(&log, LOG_TAIL).and_then(|t| last_upgrade(&t));
        }
        let since = self.last.as_ref().map_or(0.0, |l| l.at);
        Updates {
            supported,
            checked: self.checked.at,
            errors: self.checked.errors.clone(),
            pending: self.pending.clone(),
            news: self
                .checked
                .news
                .iter()
                .filter(|n| n.at > since)
                .cloned()
                .collect(),
            merge: self
                .checked
                .merge
                .iter()
                .filter(|p| Path::new(p).symlink_metadata().is_ok())
                .cloned()
                .collect(),
            last: self.last.clone(),
            reboot,
            run,
            security: self.security.clone(),
        }
    }

    /// Installed kernels: each one's modules say which package they are from.
    fn kernels(&self) -> Vec<String> {
        let dir = std::fs::read_dir(self.root.join("usr/lib/modules"));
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
        let modules = self.root.join("usr/lib/modules");
        if !modules.join(kernel).join("kernel").is_dir() {
            let newest = std::fs::read_dir(&modules)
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
                    since: changed(&modules).map(secs).unwrap_or_default(),
                });
            }
        }
        let running = super::read_trim(self.root.join("sys/module/nvidia/version"))?;
        let link = NVML.iter().map(|p| self.root.join(p));
        let (link, target) = link
            .filter_map(|p| std::fs::read_link(&p).ok().map(|t| (p, t)))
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
            since: unpacked(&link),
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
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name may hold spaces and parentheses; fields follow the last ')'.
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The process still runs and is the same one.
fn alive(pid: u32, start: u64) -> bool {
    pid != 0 && start_ticks(pid).is_some_and(|s| start == 0 || s == start)
}

/// The last `max` bytes of a file.
fn tail(p: &Path, max: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(max))).ok()?;
    let mut b = vec![];
    f.take(max).read_to_end(&mut b).ok()?;
    Some(String::from_utf8_lossy(&b).into_owned())
}

/// The last full system upgrade that installed something, from pacman.log.
fn last_upgrade(log: &str) -> Option<Upgrade> {
    let (mut last, mut open, mut n) = (None, false, 0);
    for l in log.lines() {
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
        r.seen = None;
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
        r.seen = None;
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
