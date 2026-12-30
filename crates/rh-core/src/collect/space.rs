//! Space that can be had back, and Snapper's snapshots with the boot
//! partition their entries fill. Sizing a directory reads all of it, so both
//! run on helper threads, only while the drawer is open.

use super::storage::{parse_mountinfo, real_path, statvfs, MountEntry};
use super::{read, units};
use crate::background::Job;
use crate::model::{LimineSync, Reclaim, SnapperConfig, Snapshots};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SIZE_EVERY: Duration = Duration::from_secs(60);
const SNAPSHOTS_EVERY: Duration = Duration::from_secs(30);

/// The second overrides the first, key by key.
const LIMINE_CONFS: [&str; 2] = ["etc/limine-snapper-sync.conf", "etc/default/limine"];
const LIMINE_UNIT: &str = "limine-snapper-sync.service";
/// limine-snapper-sync's own default for LIMIT_USAGE_PERCENT.
const LIMIT: f32 = 85.0;

/// What a directory and everything in it takes on disk.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Size {
    pub bytes: u64,
    /// Some of it could not be read.
    pub partial: bool,
}

/// Adds up a directory the way `du -x` does: blocks on disk, a file with
/// several names once, no links followed and no other filesystem entered.
#[cfg(unix)]
pub fn size_of(root: &Path) -> Option<Size> {
    use std::os::unix::ffi::OsStrExt;
    // libc's lstat, not std's: std asks with statx, which mounts an automount
    // point it is pointed at.
    let stat = |p: &Path| -> Option<libc::stat> {
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        // SAFETY: a zeroed stat is valid, and lstat only writes into it.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::lstat(c.as_ptr(), &mut st) } == 0).then_some(st)
    };
    let top = stat(root)?;
    if top.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return None;
    }
    let mut out = Size {
        bytes: top.st_blocks as u64 * 512,
        partial: false,
    };
    let mut seen = std::collections::HashSet::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(list) = std::fs::read_dir(&dir) else {
            out.partial = true;
            continue;
        };
        for e in list.flatten() {
            let path = e.path();
            // Gone since it was listed.
            let Some(st) = stat(&path) else { continue };
            if st.st_dev != top.st_dev {
                continue;
            }
            let is_dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
            if !is_dir && st.st_nlink > 1 && !seen.insert(st.st_ino) {
                continue;
            }
            out.bytes += st.st_blocks as u64 * 512;
            if is_dir {
                dirs.push(path);
            }
        }
    }
    Some(out)
}

#[cfg(not(unix))]
pub fn size_of(_root: &Path) -> Option<Size> {
    None
}

/// Like [`size_of`], stopping cleanly when `deadline` passes and marking
/// `partial = true`. Never wakes an automount because it uses `libc::lstat`.
#[cfg(unix)]
pub fn size_of_within(root: &Path, deadline: Instant) -> Option<Size> {
    use std::os::unix::ffi::OsStrExt;
    let stat = |p: &Path| -> Option<libc::stat> {
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        // SAFETY: a zeroed stat is valid, and lstat only writes into it.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::lstat(c.as_ptr(), &mut st) } == 0).then_some(st)
    };
    let top = stat(root)?;
    if top.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return None;
    }
    let mut out = Size {
        bytes: top.st_blocks as u64 * 512,
        partial: false,
    };
    let mut seen = std::collections::HashSet::new();
    let mut dirs = vec![root.to_path_buf()];
    let mut visited = 0u32;
    'walk: while let Some(dir) = dirs.pop() {
        if visited & 511 == 0 && Instant::now() >= deadline {
            out.partial = true;
            break;
        }
        let Ok(list) = std::fs::read_dir(&dir) else {
            out.partial = true;
            continue;
        };
        for e in list.flatten() {
            visited = visited.wrapping_add(1);
            if visited & 511 == 0 && Instant::now() >= deadline {
                out.partial = true;
                break 'walk;
            }
            let path = e.path();
            let Some(st) = stat(&path) else { continue };
            if st.st_dev != top.st_dev {
                continue;
            }
            let is_dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
            if !is_dir && st.st_nlink > 1 && !seen.insert(st.st_ino) {
                continue;
            }
            out.bytes += st.st_blocks as u64 * 512;
            if is_dir {
                dirs.push(path);
            }
        }
    }
    Some(out)
}

#[cfg(not(unix))]
pub fn size_of_within(_root: &Path, _deadline: Instant) -> Option<Size> {
    None
}

/// Scans each configured directory and its immediate subdirectories within
/// `per_root_budget`, keeping the top 10 children by size. Skips missing paths
/// and automount points that are not mounted.
#[cfg(unix)]
pub fn scan_growth(
    paths: &[String],
    per_root_budget: Duration,
) -> Vec<crate::storage_growth::ScannedDir> {
    use crate::storage_growth::{ScannedChild, ScannedDir};
    use std::os::unix::ffi::OsStrExt;
    let mounts = parse_mountinfo(&read("/proc/self/mountinfo").unwrap_or_default());
    let mut targets: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_real: Vec<PathBuf> = Vec::new();
    for raw in paths {
        let expanded = crate::paths::expand(raw);
        let Some(real) = real_path(&mounts, &expanded) else {
            continue;
        };
        if seen_real.contains(&real) {
            continue;
        }
        seen_real.push(real.clone());
        targets.push((crate::printable(raw), real));
    }
    let lstat = |p: &Path| -> Option<libc::stat> {
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::lstat(c.as_ptr(), &mut st) } == 0).then_some(st)
    };
    let mut results = Vec::new();
    std::thread::scope(|s| {
        let handles: Vec<_> = targets
            .iter()
            .map(|(label, real)| {
                let label = label.clone();
                let real = real.clone();
                s.spawn(move || {
                    let top = lstat(&real)?;
                    if top.st_mode & libc::S_IFMT != libc::S_IFDIR {
                        return None;
                    }
                    let deadline = Instant::now() + per_root_budget;
                    let mut total = top.st_blocks as u64 * 512;
                    let mut partial = false;
                    let mut children = Vec::new();
                    let Ok(rd) = std::fs::read_dir(&real) else {
                        return Some(ScannedDir {
                            path: crate::printable(&real.to_string_lossy()),
                            label,
                            bytes: total,
                            partial: true,
                            children: vec![],
                        });
                    };
                    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                    entries.sort();
                    let mut seen_inodes = std::collections::HashSet::new();
                    for child in entries {
                        if Instant::now() >= deadline {
                            partial = true;
                            break;
                        }
                        let Some(st) = lstat(&child) else { continue };
                        if st.st_dev != top.st_dev {
                            continue;
                        }
                        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                            let Some(sz) = size_of_within(&child, deadline) else {
                                partial = true;
                                continue;
                            };
                            total = total.saturating_add(sz.bytes);
                            if sz.partial {
                                partial = true;
                            }
                            let name = child
                                .file_name()
                                .map(|n| crate::printable(&n.to_string_lossy()))
                                .unwrap_or_default();
                            children.push(ScannedChild {
                                name,
                                path: crate::printable(&child.to_string_lossy()),
                                bytes: sz.bytes,
                                partial: sz.partial,
                            });
                        } else if st.st_nlink <= 1 || seen_inodes.insert(st.st_ino) {
                            total = total.saturating_add(st.st_blocks as u64 * 512);
                        }
                    }
                    children
                        .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
                    children.truncate(10);
                    Some(ScannedDir {
                        path: crate::printable(&real.to_string_lossy()),
                        label,
                        bytes: total,
                        partial,
                        children,
                    })
                })
            })
            .collect();
        for h in handles {
            if let Ok(Some(dir)) = h.join() {
                results.push(dir);
            }
        }
    });
    results.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));
    results
}

#[cfg(not(unix))]
pub fn scan_growth(
    _paths: &[String],
    _per_root_budget: Duration,
) -> Vec<crate::storage_growth::ScannedDir> {
    vec![]
}

/// Whether another filesystem is mounted somewhere below `dir`: deleting
/// what is in `dir` would empty that too.
pub fn holds_a_mount(dir: &Path) -> bool {
    let mounts = parse_mountinfo(&read("/proc/self/mountinfo").unwrap_or_default());
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    mounts
        .iter()
        .map(|m| Path::new(&m.mount))
        .any(|m| m != dir && m.starts_with(&dir))
}

/// Packages in pacman's cache, their signatures not counted.
fn is_package(name: &str) -> bool {
    name.contains(".pkg.tar") && !name.ends_with(".sig") && !name.ends_with(".part")
}

fn count(dir: &Path, what: impl Fn(&str) -> bool) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| what(&e.file_name().to_string_lossy()))
        .count() as u64
}

/// Sizes the trash, pacman's cache and `caches`, leaving out what is not
/// there, is empty or sits behind an automount point nobody opened.
pub fn reclaimable(caches: &[String]) -> Vec<Reclaim> {
    let mounts = parse_mountinfo(&read("/proc/self/mountinfo").unwrap_or_default());
    let mut want: Vec<(&str, PathBuf)> = vec![
        ("trash", crate::paths::trash_dir()),
        ("packages", crate::paths::PACMAN_CACHE.into()),
    ];
    want.extend(caches.iter().map(|c| ("cache", crate::paths::expand(c))));
    let mut out = measure(&mounts, want);
    if let Some(r) = agent_storage_reclaim(&agent_storage_report_path()) {
        out.push(r);
    }
    out
}

fn agent_storage_report_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::expand("~/.local/state"));
    base.join("switchyard/agent-storage.json")
}

/// Reads Switchyard's saved `agent-storage.json` report without walking
/// `~/.t3` or `~/.claude`.
pub fn agent_storage_reclaim(report_path: &Path) -> Option<Reclaim> {
    let raw = std::fs::read_to_string(report_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let bytes = val.get("reclaimable_bytes").and_then(|v| v.as_u64())?;
    let safe_wt = val
        .get("safe_worktree_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cold_tx = val
        .get("cold_jsonl_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let items = safe_wt.saturating_add(cold_tx);
    if bytes == 0 || items == 0 {
        return None;
    }
    let path = crate::paths::expand("~/.t3/worktrees");
    Some(Reclaim {
        kind: "agent-storage".into(),
        path: crate::printable(&path.to_string_lossy()),
        bytes,
        items,
        partial: false,
    })
}

fn measure(mounts: &[MountEntry], want: Vec<(&str, PathBuf)>) -> Vec<Reclaim> {
    let mut seen: Vec<PathBuf> = vec![];
    let mut out = vec![];
    for (kind, path) in want {
        let Some(real) = real_path(mounts, &path) else {
            continue;
        };
        if seen.contains(&real) {
            continue;
        }
        let items = match kind {
            "trash" => count(&real.join("files"), |_| true),
            "packages" => count(&real, is_package),
            _ => count(&real, |_| true),
        };
        let Some(size) = size_of(&real) else { continue };
        seen.push(real);
        if items == 0 && !size.partial {
            continue;
        }
        out.push(Reclaim {
            kind: kind.into(),
            path: crate::printable(&path.to_string_lossy()),
            bytes: size.bytes,
            items,
            partial: size.partial,
        });
    }
    out
}

/// The value of `key` in a file of shell assignments (`KEY="value"`), the
/// last one if it is there twice. Commented lines do not count.
pub fn shell_value(text: &str, key: &str) -> Option<String> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.trim().split_once('=')?;
            if k.trim_end() != key {
                return None;
            }
            let v = v.trim();
            let v = match v.chars().next() {
                Some(q @ ('"' | '\'')) => v[1..].split(q).next()?,
                _ => v.split([' ', '\t', '#']).next()?,
            };
            Some(crate::printable(v))
        })
        .next_back()
        .filter(|v| !v.is_empty())
}

/// `LIMIT_USAGE_PERCENT`, or the tool's own default when it is not set or
/// means nothing.
pub fn usage_limit(conf: &str) -> f32 {
    shell_value(conf, "LIMIT_USAGE_PERCENT")
        .and_then(|v| v.trim_end_matches('%').parse().ok())
        .filter(|v| (1.0..=100.0).contains(v))
        .unwrap_or(LIMIT)
}

/// A config's snapshots: a numbered directory each in its `.snapshots`.
fn snapper(root: &Path, name: String) -> SnapperConfig {
    let conf = read(root.join("etc/snapper/configs").join(&name));
    let subvolume = conf.and_then(|t| shell_value(&t, "SUBVOLUME"));
    let mut out = SnapperConfig {
        name,
        subvolume: subvolume.unwrap_or_default(),
        ..Default::default()
    };
    if out.subvolume.is_empty() {
        return out;
    }
    let dir = root
        .join(out.subvolume.trim_start_matches('/'))
        .join(".snapshots");
    let Ok(list) = std::fs::read_dir(&dir) else {
        return out;
    };
    let numbers: Vec<u64> = list
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    out.count = Some(numbers.len() as u64);
    out.newest = numbers
        .iter()
        .max()
        .and_then(|n| {
            let m = std::fs::symlink_metadata(dir.join(n.to_string())).ok()?;
            m.modified().ok()
        })
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64());
    out
}

/// Where the boot partition is mounted, found the way limine-snapper-sync
/// finds it: where its config says, else `/boot` or the EFI partition,
/// whichever is FAT. False when nothing is mounted there; an automount point
/// nobody opened is not, and is left asleep.
fn boot_partition(mounts: &[MountEntry], conf: &str) -> (String, bool) {
    let fat = |p: &String| mounts.iter().any(|m| m.mount == *p && m.fstype == "vfat");
    let set = |k: &str| shell_value(conf, k);
    let guess: Vec<String> = match set("BOOT_PATH") {
        Some(p) => vec![p],
        None => std::iter::once("/boot".to_string())
            .chain(set("ESP_PATH"))
            .chain(["/efi", "/boot/efi", "/limine"].map(String::from))
            .collect(),
    };
    match guess.iter().find(|p| fat(p)) {
        Some(p) => (p.clone(), true),
        None => (guess[0].clone(), false),
    }
}

/// Snapper's configs and limine-snapper-sync under `root`; `None` on a
/// machine with neither. `state` asks systemd about the service.
fn snapshots(
    root: &Path,
    mounts: &[MountEntry],
    state: impl Fn(&str) -> Option<units::Listed>,
) -> Option<Snapshots> {
    let mut names: Vec<String> = std::fs::read_dir(root.join("etc/snapper/configs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.') && !n.ends_with('~'))
        .collect();
    names.sort();
    let confs = LIMINE_CONFS.map(|c| read(root.join(c)));
    // The first is the package's own: without it the tool is not there.
    let conf = confs[0]
        .is_some()
        .then(|| confs.map(Option::unwrap_or_default).join("\n"));
    let limine = conf.map(|conf| {
        let (boot, mounted) = boot_partition(mounts, &conf);
        let size = mounted
            .then(|| statvfs(&boot).ok())
            .flatten()
            .unwrap_or_default();
        LimineSync {
            boot,
            total: size.total,
            used: size.used,
            limit: usage_limit(&conf),
            state: state(LIMINE_UNIT)
                .map(|u| match u.load.as_str() {
                    "not-found" => u.load,
                    _ => u.active,
                })
                .unwrap_or_default(),
            plugin: count(&root.join("usr/lib/snapper/plugins"), |n| {
                n.contains("limine-snapper-sync")
            }) > 0,
        }
    });
    if names.is_empty() && limine.is_none() {
        return None;
    }
    Some(Snapshots {
        configs: names.into_iter().map(|n| snapper(root, n)).collect(),
        limine,
    })
}

#[derive(Default)]
pub struct Watcher {
    reclaim: Job<Vec<Reclaim>>,
    snapshots: Job<Option<Snapshots>>,
}

impl Watcher {
    /// `shown` while the Storage tab is, or when nobody said which tab is:
    /// otherwise the last answers will do.
    pub fn sample(&mut self, shown: bool, caches: &[String]) -> (Vec<Reclaim>, Option<Snapshots>) {
        if !shown || !cfg!(target_os = "linux") {
            return (self.reclaim.last(), self.snapshots.last());
        }
        let caches = caches.to_vec();
        (
            self.reclaim
                .poll(SIZE_EVERY, move || Some(reclaimable(&caches))),
            self.snapshots.poll(SNAPSHOTS_EVERY, || {
                let mounts = parse_mountinfo(&read("/proc/self/mountinfo").unwrap_or_default());
                Some(snapshots("/".as_ref(), &mounts, units::system_unit))
            }),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// In memory where there is such a place: ZFS compresses, and says what a
    /// new file takes only seconds later.
    fn dir(name: &str) -> PathBuf {
        let shm = PathBuf::from("/dev/shm");
        let base = if shm.is_dir() {
            shm
        } else {
            std::env::temp_dir()
        };
        let d = base.join(format!("rh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn sizes_count_a_file_once_and_never_wake_an_automount() {
        let root = dir("space");
        let trash = root.join("Trash");
        std::fs::create_dir_all(trash.join("files/old")).unwrap();
        std::fs::write(trash.join("files/old/a"), vec![1u8; 300_000]).unwrap();
        let one = size_of(&trash).unwrap();
        assert!(one.bytes >= 300_000 && !one.partial, "{one:?}");
        // A second name and a link out of the directory add no file.
        std::fs::hard_link(trash.join("files/old/a"), trash.join("files/b")).unwrap();
        std::os::unix::fs::symlink("/usr", trash.join("files/usr")).unwrap();
        assert!(size_of(&trash).unwrap().bytes < one.bytes + 100_000);

        let r = root.to_string_lossy();
        let mounts = parse_mountinfo(&format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 0:62 / {r}/auto rw - autofs systemd-1 rw\n"
        ));
        std::fs::create_dir_all(root.join("auto/cache/x")).unwrap();
        std::os::unix::fs::symlink("auto/cache", root.join("link")).unwrap();
        std::os::unix::fs::symlink("Trash", root.join("again")).unwrap();
        let got = measure(
            &mounts,
            vec![
                ("trash", trash.clone()),
                ("cache", root.join("auto/cache")),
                ("cache", root.join("link")),
                ("cache", root.join("again")),
                ("cache", root.join("nowhere")),
            ],
        );
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].kind.as_str(), got[0].items), ("trash", 3));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reads_the_boot_limit() {
        // Lines of /etc/limine-snapper-sync.conf as shipped.
        let conf = "### It is flexible, based on LIMIT_USAGE_PERCENT without warning.\n#ESP_PATH=\"/boot\"\nLIMIT_USAGE_PERCENT=85\nEXCLUDE_SNAPSHOT_ENTRIES=\"Windows*, windows*\"\n";
        assert_eq!(usage_limit(conf), 85.0);
        assert_eq!(shell_value(conf, "ESP_PATH"), None);
        assert_eq!(usage_limit("LIMIT_USAGE_PERCENT=\"70\" # small\n"), 70.0);
        assert_eq!(usage_limit("LIMIT_USAGE_PERCENT=60 # small\n"), 60.0);
        for bad in [
            "",
            "#LIMIT_USAGE_PERCENT=20",
            "LIMIT_USAGE_PERCENT=",
            "LIMIT_USAGE_PERCENT=900",
        ] {
            assert_eq!(usage_limit(bad), LIMIT, "{bad}");
        }
    }

    #[test]
    fn finds_the_boot_partition_and_leaves_an_automount_asleep() {
        let mounts = parse_mountinfo(
            "1 0 8:2 / / rw - btrfs /dev/sda2 rw\n2 1 0:62 / /efi rw - autofs systemd-1 rw\n3 1 8:1 / /boot rw - vfat /dev/sda1 rw\n",
        );
        let at = |conf: &str| boot_partition(&mounts, conf);
        assert_eq!(at(""), ("/boot".into(), true));
        assert_eq!(at("ESP_PATH=/efi"), ("/boot".into(), true));
        assert_eq!(at("BOOT_PATH=\"/efi\""), ("/efi".into(), false));
        assert_eq!(boot_partition(&mounts[..2], ""), ("/boot".into(), false));
    }

    #[test]
    fn counts_snapshots_it_may_read_and_says_which_it_may_not() {
        let root = dir("snapper");
        let state = |_: &str| None;
        assert_eq!(snapshots(&root, &[], state), None);
        let conf = root.join("etc/snapper/configs");
        std::fs::create_dir_all(&conf).unwrap();
        std::fs::write(conf.join("root"), "SUBVOLUME=\"/\"\nFSTYPE=\"btrfs\"\n").unwrap();
        std::fs::write(conf.join("sites"), "SUBVOLUME=\"/home/sites\"\n").unwrap();
        for n in ["33", "1360", "1361", "tmp"] {
            std::fs::create_dir_all(root.join(".snapshots").join(n)).unwrap();
        }
        let s = snapshots(&root, &[], state).unwrap();
        assert_eq!(s.limine, None);
        assert_eq!(
            (s.configs[0].name.as_str(), s.configs[0].count),
            ("root", Some(3))
        );
        assert!(s.configs[0].newest.is_some());
        assert_eq!(
            (s.configs[1].name.as_str(), s.configs[1].count),
            ("sites", None)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reads_agent_storage_report_without_walking() {
        let root = dir("agent-storage");
        let report = root.join("agent-storage.json");
        assert_eq!(agent_storage_reclaim(&report), None);

        std::fs::write(
            &report,
            r#"{"reclaimable_bytes":0,"safe_worktree_count":0,"cold_jsonl_count":0}"#,
        )
        .unwrap();
        assert_eq!(agent_storage_reclaim(&report), None);

        std::fs::write(
            &report,
            r#"{"reclaimable_bytes":5368709120,"safe_worktree_count":3,"cold_jsonl_count":12}"#,
        )
        .unwrap();
        let got = agent_storage_reclaim(&report).unwrap();
        assert_eq!(got.kind, "agent-storage");
        assert_eq!(got.bytes, 5_368_709_120);
        assert_eq!(got.items, 15);
        assert!(!got.partial);
        let _ = std::fs::remove_dir_all(&root);
    }
}
