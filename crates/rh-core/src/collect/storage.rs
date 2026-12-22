//! Disks and the filesystems on them, found from `/proc/self/mountinfo` with
//! no config.
//!
//! - btrfs subvolumes and bind mounts fold into one filesystem, keyed by its
//!   source device, and filesystems fold into their physical disk.
//! - Network shares are sized on a helper thread with a deadline, so a NAS
//!   that went away never stalls a sample.
//! - Automount points that have nothing mounted show as "on demand". They are
//!   never touched, so opening the drawer does not wake a share.

use super::hwmon::Reading;
use super::{read, read_trim};
use crate::model::{Disk, DiskKind, Filesystem};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const LOCAL: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "vfat", "exfat", "ntfs", "ntfs3", "fuseblk",
    "zfs", "bcachefs", "jfs", "reiserfs", "hfsplus", "apfs",
];
const NETWORK: &[&str] = &[
    "cifs",
    "smb3",
    "nfs",
    "nfs4",
    "fuse.sshfs",
    "fuse.rclone",
    "9p",
    "ceph",
    "glusterfs",
];
const SKIP_UNDER: &[&str] = &[
    "/proc",
    "/sys",
    "/dev",
    "/run/user",
    "/run/credentials",
    "/snap",
    "/var/lib/docker",
    "/var/lib/containers",
    "/mnt/.ix-apps",
];
const ZFS_SIZE_SKIP_UNDER: &[&str] = &[
    "/proc",
    "/sys",
    "/dev",
    "/run/user",
    "/run/credentials",
    "/snap",
    "/var/lib/docker",
    "/var/lib/containers",
];

/// How long filesystems get to report their sizes before the sample moves
/// on.
const NET_DEADLINE: Duration = Duration::from_millis(300);
/// A filesystem whose size query has been out this long is "not answering".
const STALE_AFTER: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    /// The mount's id and the id of the mount it sits on.
    pub id: u32,
    pub parent: u32,
    /// The directory of the filesystem that is mounted (`/` unless it is a
    /// bind mount or a btrfs subvolume).
    pub root: String,
    pub mount: String,
    pub opts: String,
    pub fstype: String,
    pub source: String,
    /// The filesystem itself (not just this mount of it) is read-only.
    pub super_ro: bool,
    /// The kernel stopped writing to it after an error.
    pub emergency: bool,
    /// For a network share, the server it talks to: `addr=` from the
    /// filesystem's options, else the host in the source.
    pub server: Option<String>,
}

/// The server behind a share: `addr=` in its super options (cifs and nfs
/// put the resolved address there), else the host in `//host/share` or
/// `host:/export`.
pub fn share_server(source: &str, super_opts: &str) -> Option<String> {
    if let Some(a) = super_opts.split(',').find_map(|o| o.strip_prefix("addr=")) {
        return Some(a.to_string());
    }
    if let Some(rest) = source.strip_prefix("//") {
        return rest
            .split('/')
            .next()
            .filter(|h| !h.is_empty())
            .map(String::from);
    }
    source
        .split_once(":/")
        .map(|(h, _)| h.to_string())
        .filter(|h| !h.is_empty())
}

/// Decodes the octal escapes mountinfo uses for spaces and friends.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    crate::printable(&String::from_utf8_lossy(&out))
}

pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let l: Vec<&str> = left.split(' ').collect();
            let r: Vec<&str> = right.split(' ').collect();
            if l.len() < 6 || r.len() < 2 {
                return None;
            }
            let source = unescape(r[1]);
            let server = NETWORK
                .contains(&r[0])
                .then(|| share_server(&source, r.get(2).copied().unwrap_or("")))
                .flatten();
            let super_opts: Vec<&str> = r.get(2).map_or(vec![], |o| o.split(',').collect());
            Some(MountEntry {
                super_ro: super_opts.contains(&"ro"),
                // ext4 since 6.15; older kernels set plain `ro`.
                emergency: super_opts
                    .iter()
                    .any(|o| ["emergency_ro", "shutdown"].contains(o)),
                id: l[0].parse().ok()?,
                parent: l[1].parse().ok()?,
                root: unescape(l[3]),
                mount: unescape(l[4]),
                opts: l[5].to_string(),
                fstype: r[0].to_string(),
                source,
                server,
            })
        })
        .collect()
}

/// Whether `path` is `at` or inside it.
fn under(path: &str, at: &str) -> bool {
    at == "/"
        || path == at
        || path
            .strip_prefix(at)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The mount a path really leads to, walking the mount tree the way the
/// kernel does. Something mounted over a path (a share over a local disk, an
/// automount over a share) hides what was there, and mountinfo lists both.
fn resolve<'a>(entries: &'a [MountEntry], path: &str) -> Option<&'a MountEntry> {
    let has_parent = |e: &MountEntry| entries.iter().any(|p| p.id == e.parent && p.id != e.id);
    let root = entries.iter().find(|e| e.mount == "/" && !has_parent(e));
    let (mut cur, mut at_root) = match root {
        Some(r) => (r, true),
        // A chroot whose own directory is not a mount point has no `/` entry
        // in mountinfo: start from the unlisted-parent mount covering `path`.
        None => {
            let r = entries
                .iter()
                .filter(|e| !has_parent(e) && under(path, &e.mount))
                .min_by_key(|e| e.mount.len())?;
            (r, false)
        }
    };
    // Each step goes to a mount that sits on the last one, so this ends;
    // the bound is for a mountinfo that does not make sense.
    for _ in 0..entries.len() {
        let next = entries
            .iter()
            .filter(|e| {
                e.parent == cur.id
                    && e.id != cur.id
                    && under(path, &e.mount)
                    // A process's own `/` is fixed once above `rootfs`; mounts
                    // stacked on `/` afterwards do not cross it.
                    && !(at_root && e.mount == "/" && cur.fstype != "rootfs")
            })
            .min_by_key(|e| e.mount.len());
        match next {
            Some(n) => {
                at_root = at_root && n.mount == "/";
                cur = n;
            }
            None => break,
        }
    }
    Some(cur)
}

fn skipped(mount: &str) -> bool {
    SKIP_UNDER
        .iter()
        .any(|p| mount == *p || mount.starts_with(&format!("{p}/")))
}

fn zfs_size_skipped(mount: &str) -> bool {
    ZFS_SIZE_SKIP_UNDER
        .iter()
        .any(|p| mount == *p || mount.starts_with(&format!("{p}/")))
}

/// The disk a block device lives on: through device-mapper slaves (LUKS,
/// LVM) and from partition to whole disk.
fn disk_of(name: &str, depth: usize) -> String {
    let base = Path::new("/sys/class/block").join(name);
    if depth < 4 {
        if let Ok(rd) = std::fs::read_dir(base.join("slaves")) {
            if let Some(first) = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .min()
            {
                return disk_of(&first, depth + 1);
            }
        }
    }
    if base.join("partition").exists() {
        if let Ok(real) = std::fs::canonicalize(&base) {
            if let Some(parent) = real.parent().and_then(|p| p.file_name()) {
                return parent.to_string_lossy().to_string();
            }
        }
    }
    name.to_string()
}

fn model_of(disk: &str) -> Option<String> {
    let dev = Path::new("/sys/class/block").join(disk).join("device");
    read_trim(dev.join("model")).map(|m| m.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The words of an OS error without its number: "Stale file handle".
fn error_text(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.split_once(" (os error") {
        Some((words, _)) => words.to_string(),
        None => s,
    }
}

/// Sizes in bytes, and how many files fit where that is a fixed number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sizes {
    pub total: u64,
    pub used: u64,
    pub avail: u64,
    pub inodes: u64,
    pub inodes_free: u64,
}

#[cfg(unix)]
pub fn statvfs(path: &str) -> std::io::Result<Sizes> {
    let c = std::ffi::CString::new(path)?;
    // SAFETY: an all-zero statvfs is valid, and the call only writes into it.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid C string and s is ours.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let f = s.f_frsize as u64;
    let total = s.f_blocks as u64 * f;
    let free = s.f_bfree as u64 * f;
    Ok(Sizes {
        total,
        used: total.saturating_sub(free),
        avail: s.f_bavail as u64 * f,
        inodes: s.f_files as u64,
        inodes_free: s.f_ffree as u64,
    })
}

#[cfg(not(unix))]
pub fn statvfs(_path: &str) -> std::io::Result<Sizes> {
    Err(std::io::ErrorKind::Unsupported.into())
}

fn combine_zfs_sizes(samples: &[Sizes]) -> Sizes {
    let mut used = 0u64;
    let mut avail = 0u64;
    let mut inodes_used = 0u64;
    let mut inodes_free = 0u64;
    for s in samples {
        used = used.saturating_add(s.used);
        avail = avail.max(s.avail);
        inodes_used = inodes_used.saturating_add(s.inodes.saturating_sub(s.inodes_free));
        inodes_free = inodes_free.max(s.inodes_free);
    }
    Sizes {
        total: used.saturating_add(avail),
        used,
        avail,
        inodes: inodes_used.saturating_add(inodes_free),
        inodes_free,
    }
}

fn statvfs_group(paths: &[String]) -> std::io::Result<Sizes> {
    if paths.len() <= 1 {
        return match paths.first() {
            Some(p) => statvfs(p),
            None => Err(std::io::ErrorKind::NotFound.into()),
        };
    }
    let mut ok = Vec::with_capacity(paths.len());
    let mut first_err = None;
    for p in paths {
        match statvfs(p) {
            Ok(s) => ok.push(s),
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if ok.is_empty() {
        Err(first_err.unwrap_or_else(|| std::io::ErrorKind::NotFound.into()))
    } else {
        Ok(combine_zfs_sizes(&ok))
    }
}

struct Probe {
    /// The sizes and how long the query took, in milliseconds.
    rx: Receiver<(std::io::Result<Sizes>, f32)>,
    since: Instant,
}

/// Whether a share's server answers ping, asked while the share is stale.
#[derive(Default)]
struct HostCheck {
    rx: Option<Receiver<bool>>,
    up: Option<bool>,
    at: Option<Instant>,
}

/// How often a stale share's server is pinged.
const HOST_EVERY: Duration = Duration::from_secs(10);

/// What one filesystem's size query came back with.
struct Size {
    sizes: Option<Sizes>,
    stale: bool,
    /// The query answered with an error.
    error: Option<String>,
    /// The error says the filesystem is not ours to look at.
    private: bool,
    ms: Option<f32>,
}

#[derive(Default)]
pub struct Storage {
    probes: HashMap<(u32, String), Probe>,
    last: HashMap<(u32, String), Sizes>,
    /// How long each filesystem's last answered query took.
    took: HashMap<(u32, String), f32>,
    hosts: HashMap<String, HostCheck>,
    models: HashMap<(String, String), Option<String>>,
}

/// ZFS snapshot mounts (automounted under `.zfs/snapshot/` or bind-mounted)
/// always have a read-only superblock (`SB_RDONLY`) even when the VFS mount
/// carries `rw`, and their `statvfs` usage duplicates the parent dataset.
fn is_zfs_snapshot(e: &MountEntry) -> bool {
    e.fstype == "zfs"
        && (e.source.contains('@')
            || e.mount.contains("/.zfs/snapshot/")
            || e.mount.ends_with("/.zfs/snapshot"))
}

/// A filesystem's mount is writable while its superblock became read-only
/// (or ext4 entered emergency read-only mode): what an error does.
/// ZFS snapshot mounts are excluded because their superblock is always read-only.
fn is_turned_readonly(e: &MountEntry) -> bool {
    if is_zfs_snapshot(e) {
        return false;
    }
    let mount_rw = e.opts.split(',').any(|o| o == "rw");
    e.emergency || (mount_rw && e.super_ro)
}

fn zfs_pool(source: &str) -> &str {
    source.split(['/', '@']).next().unwrap_or(source)
}

fn group_key(e: &MountEntry) -> String {
    if e.fstype == "zfs" {
        zfs_pool(&e.source).to_string()
    } else {
        e.source.clone()
    }
}

struct GroupedMount {
    source: String,
    fstype: String,
    mounts: Vec<String>,
    probe_key: (u32, String),
    size_paths: Vec<String>,
    readonly: bool,
    server: Option<String>,
}

fn group_mounts(
    entries: &[&MountEntry],
    hide: &[String],
) -> (Vec<GroupedMount>, Vec<String>, HashSet<String>) {
    let filtered: Vec<&MountEntry> = entries
        .iter()
        .copied()
        .filter(|e| !is_zfs_snapshot(e))
        .collect();
    let entries = filtered.as_slice();
    // key -> (fstype, (mount, id), readonly)
    type SourceGroup = (String, Vec<(String, u32)>, bool);
    let mut by_source: BTreeMap<String, SourceGroup> = BTreeMap::new();
    // pool -> (dataset source -> (is_root, mount path))
    let mut zfs_datasets: HashMap<String, BTreeMap<String, (bool, String)>> = HashMap::new();
    for e in entries {
        if e.fstype != "zfs" || zfs_size_skipped(&e.mount) {
            continue;
        }
        let is_root = e.root == "/";
        let slot = zfs_datasets
            .entry(zfs_pool(&e.source).to_string())
            .or_default();
        match slot.get(&e.source) {
            Some((prev_root, prev_mount))
                if (!prev_root, prev_mount.len(), prev_mount.as_str())
                    <= (!is_root, e.mount.len(), e.mount.as_str()) => {}
            _ => {
                slot.insert(e.source.clone(), (is_root, e.mount.clone()));
            }
        }
    }
    // Mount points that show a filesystem's own root rather than a bind
    // of one of its directories.
    let top: Vec<&str> = entries
        .iter()
        .filter(|e| e.root == "/")
        .map(|e| e.mount.as_str())
        .collect();
    let mut on_demand = vec![];
    // Filesystems the kernel stopped writing to: in emergency mode, or
    // superblock read-only beneath a writable mount.
    let mut turned: HashSet<String> = HashSet::new();
    for e in entries {
        if LOCAL.contains(&e.fstype.as_str()) && is_turned_readonly(e) {
            turned.insert(group_key(e));
        }
    }
    let servers: HashMap<String, String> = entries
        .iter()
        .filter_map(|e| Some((group_key(e), e.server.clone()?)))
        .collect();
    for e in entries {
        if skipped(&e.mount) {
            continue;
        }
        if e.fstype == "autofs" {
            if !hide.contains(&e.mount) {
                on_demand.push(e.mount.clone());
            }
            continue;
        }
        if !LOCAL.contains(&e.fstype.as_str()) && !NETWORK.contains(&e.fstype.as_str()) {
            continue;
        }
        let ro = e.opts.split(',').any(|o| o == "ro");
        let slot = by_source
            .entry(group_key(e))
            .or_insert_with(|| (e.fstype.clone(), vec![], true));
        if !slot.1.iter().any(|(m, _)| m == &e.mount) {
            slot.1.push((e.mount.clone(), e.id));
        }
        slot.2 &= ro;
    }

    let mut found = vec![];
    for (source, (fstype, mut mounts, readonly)) in by_source {
        mounts.retain(|(m, _)| !hide.contains(m));
        if mounts.is_empty() {
            continue;
        }
        // The main mount: "/", else one showing the filesystem's root
        // (`/scratch`, not its `/tmp` bind), else the shortest path.
        mounts.sort_by_key(|(m, _)| (m != "/", !top.contains(&m.as_str()), m.len(), m.clone()));
        let probe_key = (mounts[0].1, mounts[0].0.clone());
        let size_paths = if fstype == "zfs" {
            let mut paths: Vec<String> = zfs_datasets
                .get(&source)
                .map(|ds| ds.values().map(|(_, m)| m.clone()).collect())
                .unwrap_or_default();
            if let Some(pos) = paths.iter().position(|p| p == &probe_key.1) {
                paths.swap(0, pos);
            }
            if paths.is_empty() {
                vec![probe_key.1.clone()]
            } else {
                paths
            }
        } else {
            vec![probe_key.1.clone()]
        };
        let mount_names: Vec<String> = mounts.into_iter().map(|(m, _)| m).collect();
        let server = servers.get(&source).cloned();
        found.push(GroupedMount {
            source,
            fstype,
            mounts: mount_names,
            probe_key,
            size_paths,
            readonly,
            server,
        });
    }
    (found, on_demand, turned)
}

impl Storage {
    /// Sizes every filesystem on its own helper thread, all under one
    /// deadline, so three slow shares cost 300 ms, not 900. Local ones too: a
    /// failing disk or a FUSE process can hang a query like a share does.
    /// Returns each mount's freshest size and whether it stopped answering.
    fn sizes(&mut self, targets: &[((u32, String), Vec<String>)]) -> HashMap<(u32, String), Size> {
        let live: HashSet<&(u32, String)> = targets.iter().map(|(k, _)| k).collect();
        self.probes.retain(|k, _| live.contains(k));
        self.last.retain(|k, _| live.contains(k));
        self.took.retain(|k, _| live.contains(k));

        let start = Instant::now();
        for (key, paths) in targets {
            if !self.probes.contains_key(key) {
                let (tx, rx) = mpsc::channel();
                let paths = paths.clone();
                std::thread::spawn(move || {
                    let t = Instant::now();
                    let sizes = statvfs_group(&paths);
                    let _ = tx.send((sizes, t.elapsed().as_secs_f32() * 1000.0));
                });
                self.probes.insert(key.clone(), Probe { rx, since: start });
            }
        }
        let deadline = start + NET_DEADLINE;
        let mut out = HashMap::new();
        for (key, _) in targets {
            let Some(p) = self.probes.get(key) else {
                continue;
            };
            // One that is already known not to answer is not waited for.
            let left = if p.since.elapsed() > STALE_AFTER {
                Duration::ZERO
            } else {
                deadline.saturating_duration_since(Instant::now())
            };
            let (mut stale, mut error, mut private) = (false, None, false);
            match p.rx.recv_timeout(left) {
                Ok((v, ms)) => {
                    self.probes.remove(key);
                    match v {
                        Ok(v) => {
                            self.last.insert(key.clone(), v);
                            self.took.insert(key.clone(), ms);
                        }
                        Err(e) => {
                            stale = true;
                            // NotFound: a name that is not UTF-8, or a
                            // mount point that was deleted under it.
                            private = matches!(
                                e.kind(),
                                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
                            );
                            error = Some(error_text(&e));
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => stale = p.since.elapsed() > STALE_AFTER,
                Err(RecvTimeoutError::Disconnected) => {
                    self.probes.remove(key);
                    stale = true;
                }
            };
            out.insert(
                key.clone(),
                Size {
                    sizes: self.last.get(key).copied(),
                    stale,
                    error,
                    private,
                    ms: self.took.get(key).copied(),
                },
            );
        }
        out
    }

    /// Whether `server` answers ping, checked on a helper thread at most
    /// every 10 s; `None` until the first answer.
    fn host_up(&mut self, server: &str) -> Option<bool> {
        let h = self.hosts.entry(server.to_string()).or_default();
        if let Some(rx) = &h.rx {
            match rx.try_recv() {
                Ok(up) => {
                    h.up = Some(up);
                    h.rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => h.rx = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if h.rx.is_none() && h.at.is_none_or(|t| t.elapsed() >= HOST_EVERY) {
            let (tx, rx) = mpsc::channel();
            let name = server.to_string();
            std::thread::spawn(move || {
                use std::net::ToSocketAddrs;
                let up = (name.as_str(), 0)
                    .to_socket_addrs()
                    .ok()
                    .and_then(|mut a| a.next())
                    .and_then(|a| super::path::ping(a.ip()))
                    .is_some();
                let _ = tx.send(up);
            });
            h.rx = Some(rx);
            h.at = Some(Instant::now());
        }
        h.up
    }

    pub fn sample(&mut self, hide: &[String], drive_temps: &[(String, Reading)]) -> Vec<Disk> {
        let Some(text) = read("/proc/self/mountinfo") else {
            return vec![];
        };
        let entries = parse_mountinfo(&text);
        // Mounts another one hides are left out: their path leads somewhere
        // else, so asking about it would ask (or wake) the wrong filesystem.
        let entries: Vec<&MountEntry> = entries
            .iter()
            .filter(|e| resolve(&entries, &e.mount).is_some_and(|r| r.id == e.id))
            .collect();

        let (found, on_demand, turned) = group_mounts(&entries, hide);
        let asked: Vec<((u32, String), Vec<String>)> = found
            .iter()
            .map(|f| (f.probe_key.clone(), f.size_paths.clone()))
            .collect();
        let mut answers = self.sizes(&asked);

        let mut live_models: HashSet<(String, String)> = HashSet::new();
        let mut stale_servers: HashSet<String> = HashSet::new();
        let mut disks: BTreeMap<String, Disk> = BTreeMap::new();
        for GroupedMount {
            source,
            fstype,
            mounts,
            probe_key,
            readonly,
            server,
            ..
        } in found
        {
            let network = NETWORK.contains(&fstype.as_str());
            let Some(answer) = answers.remove(&probe_key) else {
                continue;
            };
            let stale = answer.stale;
            // A share that stopped answering: is its server there at all?
            let host_up = match (&server, stale) {
                (Some(s), true) => {
                    stale_servers.insert(s.clone());
                    self.host_up(s)
                }
                _ => None,
            };
            // One that has never given its size is still listed when it is
            // not answering, unless it is not ours to look at.
            let size = match answer.sizes {
                Some(s) => s,
                None if stale && !answer.private => Sizes::default(),
                None => continue,
            };
            if size.total == 0 && !stale {
                continue;
            }
            let (key, kind) = if network {
                (source.clone(), DiskKind::Network)
            } else if fstype == "zfs" {
                (source.clone(), DiskKind::Local)
            } else {
                // Only device nodes.
                let dev = Some(&source)
                    .filter(|s| s.starts_with("/dev/"))
                    .and_then(|s| std::fs::canonicalize(s).ok())
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()));
                match dev {
                    Some(d) => (disk_of(&d, 0), DiskKind::Local),
                    None => (source.clone(), DiskKind::Local),
                }
            };
            let model = if kind == DiskKind::Local {
                if fstype == "zfs" {
                    Some(format!("ZFS pool {key}"))
                } else {
                    let dev_mm = read_trim(Path::new("/sys/class/block").join(&key).join("dev"))
                        .unwrap_or_default();
                    let mkey = (key.clone(), dev_mm);
                    live_models.insert(mkey.clone());
                    self.models
                        .entry(mkey)
                        .or_insert_with(|| model_of(&key))
                        .clone()
                }
            } else {
                None
            };
            let reading = drive_temps.iter().find(|(n, _)| *n == key).map(|(_, r)| *r);
            let disk = disks.entry(key.clone()).or_insert_with(|| Disk {
                name: key.clone(),
                model,
                kind,
                temp: reading.map(|r| r.temp),
                temp_limit: reading.and_then(|r| r.limit),
                filesystems: vec![],
            });
            disk.filesystems.push(Filesystem {
                turned_readonly: turned.contains(&source),
                source,
                fstype,
                mounts,
                total: size.total,
                used: size.used,
                avail: size.avail,
                inodes: size.inodes,
                inodes_free: size.inodes_free,
                readonly,
                stale,
                error: answer.error,
                probe_ms: answer.ms.filter(|_| network),
                server,
                server_up: host_up,
            });
        }
        self.models.retain(|k, _| live_models.contains(k));
        self.hosts.retain(|k, _| stale_servers.contains(k));

        let mut out: Vec<Disk> = disks.into_values().collect();
        for d in &mut out {
            d.filesystems.sort_by(|a, b| {
                let ka = a.mounts.first().map(|m| m != "/").unwrap_or(true);
                let kb = b.mounts.first().map(|m| m != "/").unwrap_or(true);
                ka.cmp(&kb).then(a.mounts.cmp(&b.mounts))
            });
        }
        let has_root = |d: &Disk| {
            d.filesystems
                .iter()
                .any(|f| f.mounts.iter().any(|m| m == "/"))
        };
        out.sort_by(|a, b| {
            (!has_root(a))
                .cmp(&!has_root(b))
                .then((a.kind as u8).cmp(&(b.kind as u8)))
                .then(a.name.cmp(&b.name))
        });
        for m in on_demand {
            out.push(Disk {
                name: Path::new(&m)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| m.clone()),
                model: None,
                kind: DiskKind::OnDemand,
                temp: None,
                temp_limit: None,
                filesystems: vec![Filesystem {
                    source: "automount".into(),
                    fstype: "autofs".into(),
                    mounts: vec![m],
                    ..Default::default()
                }],
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MI: &str = "\
22 1 0:21 /@ / rw,noatime shared:1 - btrfs /dev/nvme0n1p2 rw,compress=zstd:3,ssd,subvol=/@
45 22 0:21 /@home /home rw,noatime shared:2 - btrfs /dev/nvme0n1p2 rw,subvol=/@home
50 22 259:5 / /data rw,relatime shared:3 - ext4 /dev/nvme1n1p1 rw
51 22 259:5 /sites /home/nate/Sites rw,relatime shared:3 - ext4 /dev/nvme1n1p1 rw
26 49 0:34 / /proc/sys/fs/binfmt_misc rw,relatime shared:13 - autofs systemd-1 rw,fd=43
256 67 0:62 / /home/nate/Rime rw,relatime shared:223 - autofs systemd-1 rw,fd=113
499 256 0:87 / /home/nate/Rime rw,relatime shared:614 - cifs //192.168.1.51/private rw,vers=3.1.1
60 22 0:70 / /mnt/My\\040Disk rw - vfat /dev/sda1 rw
";

    #[test]
    fn parses_mountinfo() {
        let e = parse_mountinfo(MI);
        assert_eq!(e.len(), 8);
        assert_eq!(
            e[0],
            MountEntry {
                id: 22,
                parent: 1,
                super_ro: false,
                emergency: false,
                root: "/@".into(),
                mount: "/".into(),
                opts: "rw,noatime".into(),
                fstype: "btrfs".into(),
                source: "/dev/nvme0n1p2".into(),
                server: None,
            }
        );
        assert_eq!(e[6].fstype, "cifs");
        assert_eq!(e[6].source, "//192.168.1.51/private");
        assert_eq!(e[6].server.as_deref(), Some("192.168.1.51"));
        assert_eq!(e[7].mount, "/mnt/My Disk");
    }

    /// A hung share mounted over a local disk, an automount over a mounted
    /// share, and a mount inside a directory another mount covered.
    const STACKED: &str = "\
42 1 0:30 / / rw - ext4 /dev/sda1 rw
50 42 259:5 / /scratch rw - ext4 /dev/sdb1 rw
51 50 0:90 / /scratch rw - fuse.sshfs nas:/scratch rw
60 42 0:91 / /media rw - cifs //nas/media rw
61 60 0:92 / /media rw - autofs systemd-1 rw
70 42 259:6 / /srv/data rw - ext4 /dev/sdc1 rw
71 42 259:7 / /srv rw - ext4 /dev/sdd1 rw
80 42 259:8 / /home rw - ext4 /dev/sde1 rw
81 80 259:9 / /home/nate/Sites rw - ext4 /dev/sdf1 rw
";

    #[test]
    fn a_path_leads_to_the_mount_on_top() {
        let e = parse_mountinfo(STACKED);
        let id = |p: &str| resolve(&e, p).unwrap().id;
        assert_eq!(id("/"), 42);
        assert_eq!(id("/scratch"), 51);
        assert_eq!(id("/scratch/x"), 51);
        assert_eq!(id("/scratchy"), 42);
        assert_eq!(id("/media"), 61);
        assert_eq!(id("/srv/data"), 71);
        assert_eq!(id("/home/nate/Sites"), 81);
        // The ordinary one: everything is where it says.
        let e = parse_mountinfo(MI);
        let e: Vec<MountEntry> = e
            .into_iter()
            .filter(|m| m.parent != 49 && m.parent != 67)
            .collect();
        assert_eq!(resolve(&e, "/home/nate/Sites").unwrap().id, 45);
    }

    #[test]
    fn reads_what_the_kernel_stopped_writing_to() {
        let e = parse_mountinfo(
            "64 42 8:1 / /data rw,noatime - ext4 /dev/sda1 ro,errors=remount-ro\n\
             65 42 8:2 / /srv rw - ext4 /dev/sdb1 rw,emergency_ro\n\
             66 42 8:3 / /home rw - ext4 /dev/sdc1 rw,errors=remount-ro\n\
             67 42 8:4 / /boot ro,relatime - ext4 /dev/sdd1 ro\n\
             68 42 8:5 / /bind ro,relatime - ext4 /dev/sde1 rw\n",
        );
        let flags: Vec<_> = e
            .iter()
            .map(|m| (m.super_ro, m.emergency, is_turned_readonly(m)))
            .collect();
        assert_eq!(
            flags,
            [
                (true, false, true),
                (false, true, true),
                (false, false, false),
                (true, false, false),
                (false, false, false),
            ]
        );
    }

    #[test]
    fn resolves_chroot_and_stacked_root_mounts() {
        // Chroot with no `/` entry in mountinfo.
        let chroot = parse_mountinfo(
            "100 22 259:1 /chroot/usr /usr rw - btrfs /dev/nvme0n1p2 rw\n\
             101 22 259:2 / /data rw - btrfs /dev/nvme1n1p1 rw\n\
             102 101 259:3 / /data/sub rw - ext4 /dev/sda1 rw\n\
             103 22 259:4 / /tmp rw - ext4 /dev/sdb1 rw\n",
        );
        assert_eq!(resolve(&chroot, "/usr").unwrap().id, 100);
        assert_eq!(resolve(&chroot, "/data").unwrap().id, 101);
        assert_eq!(resolve(&chroot, "/data/sub").unwrap().id, 102);
        assert_eq!(resolve(&chroot, "/tmp").unwrap().id, 103);

        // Real root over rootfs, plus another mount stacked on `/` later:
        // the stacked `/` is skipped and children of real `/` stay visible.
        let stacked_root = parse_mountinfo(
            "1 1 0:1 / / rw - rootfs rootfs rw\n\
             22 1 259:1 / / rw - ext4 /dev/nvme0n1p2 rw\n\
             45 22 259:2 / /home rw - ext4 /dev/nvme0n1p3 rw\n\
             99 22 259:3 / / rw - ext4 /dev/sdb1 rw\n",
        );
        assert_eq!(resolve(&stacked_root, "/").unwrap().id, 22);
        assert_eq!(resolve(&stacked_root, "/home").unwrap().id, 45);
    }

    #[test]
    fn a_dead_filesystem_is_not_waited_for() {
        let mut s = Storage::default();
        let (_tx, rx) = mpsc::channel();
        let Some(since) = Instant::now().checked_sub(Duration::from_secs(60)) else {
            return;
        };
        let key = (10, "/mnt/dead".to_string());
        s.probes.insert(key.clone(), Probe { rx, since });
        let start = Instant::now();
        let target = (key.clone(), vec![key.1.clone()]);
        let out = s.sizes(std::slice::from_ref(&target));
        assert!(out[&key].stale && out[&key].sizes.is_none());
        assert!(start.elapsed() < NET_DEADLINE);
    }

    #[cfg(unix)]
    #[test]
    fn hung_probe_is_dropped_when_mount_id_changes() {
        let mut s = Storage::default();
        let (_tx, rx) = mpsc::channel();
        let Some(since) = Instant::now().checked_sub(Duration::from_secs(60)) else {
            return;
        };
        let old = (10, "/tmp".to_string());
        s.probes.insert(old.clone(), Probe { rx, since });
        let fresh = (11, "/tmp".to_string());
        let target = (fresh.clone(), vec![fresh.1.clone()]);
        let out = s.sizes(std::slice::from_ref(&target));
        assert!(!out[&fresh].stale && out[&fresh].sizes.is_some());
        assert!(!s.probes.contains_key(&old));
    }

    #[cfg(unix)]
    #[test]
    fn an_error_is_not_a_healthy_answer() {
        let mut s = Storage::default();
        let was = Sizes {
            total: 100,
            used: 10,
            avail: 90,
            ..Default::default()
        };
        let key = (55, "/dev/null/x".to_string());
        s.last.insert(key.clone(), was);
        let target = (key.clone(), vec![key.1.clone()]);
        let out = s.sizes(std::slice::from_ref(&target));
        let a = &out[&key];
        assert!(a.stale && a.error.is_some() && !a.private);
        assert_eq!(a.sizes, Some(was));
    }

    #[test]
    fn groups_zfs_datasets_by_pool_and_skips_container_mounts() {
        let truenas = "\
22 1 0:21 / / rw,noatime - zfs boot-pool/ROOT/25.04.1 rw,xattr
45 22 0:22 / /var rw,noatime - zfs boot-pool/ROOT/25.04.1/var rw,xattr
46 22 0:23 / /boot/grub ro,noatime - zfs boot-pool/grub ro,xattr
50 22 0:30 / /mnt/Iceberg rw,noatime - zfs Iceberg rw,xattr
51 50 0:31 / /mnt/Iceberg/media rw,noatime - zfs Iceberg/media rw,xattr
52 50 0:32 / /mnt/Iceberg/backups rw,noatime - zfs Iceberg/backups rw,xattr
53 50 0:33 / /mnt/.ix-apps/docker rw,noatime - zfs Iceberg/ix-apps/docker rw,xattr
54 50 0:34 / /var/lib/docker/overlay2 rw - zfs Iceberg/ix-apps/overlay rw
55 50 0:31 /sub /srv/media rw - zfs Iceberg/media rw
";
        let parsed = parse_mountinfo(truenas);
        let refs: Vec<&MountEntry> = parsed.iter().collect();
        let (found, on_demand, turned) = group_mounts(&refs, &[]);
        assert!(on_demand.is_empty());
        assert!(turned.is_empty());
        assert_eq!(found.len(), 2);

        let iceberg = found.iter().find(|f| f.source == "Iceberg").unwrap();
        assert_eq!(iceberg.fstype, "zfs");
        assert_eq!(
            iceberg.mounts,
            vec![
                "/mnt/Iceberg",
                "/mnt/Iceberg/media",
                "/mnt/Iceberg/backups",
                "/srv/media",
            ]
        );
        assert_eq!(iceberg.probe_key, (50, "/mnt/Iceberg".to_string()));
        assert!(!iceberg.readonly);
        assert!(iceberg.size_paths.contains(&"/mnt/Iceberg".to_string()));
        assert!(iceberg
            .size_paths
            .contains(&"/mnt/Iceberg/media".to_string()));
        assert!(iceberg
            .size_paths
            .contains(&"/mnt/Iceberg/backups".to_string()));
        assert!(iceberg
            .size_paths
            .contains(&"/mnt/.ix-apps/docker".to_string()));
        assert!(!iceberg
            .size_paths
            .contains(&"/var/lib/docker/overlay2".to_string()));
        assert!(!iceberg.size_paths.contains(&"/srv/media".to_string()));
        assert_eq!(iceberg.size_paths.len(), 4);
        assert_eq!(iceberg.size_paths[0], "/mnt/Iceberg");

        let boot = found.iter().find(|f| f.source == "boot-pool").unwrap();
        assert_eq!(boot.fstype, "zfs");
        assert_eq!(boot.mounts[0], "/");
        assert_eq!(boot.probe_key, (22, "/".to_string()));
        assert!(!boot.readonly);
    }

    #[test]
    fn ignores_zfs_snapshot_mounts() {
        let truenas = "\
144 35 0:56 / /mnt/Iceberg rw,relatime shared:80 - zfs Iceberg rw,xattr,nfs4acl,casesensitive
147 144 0:59 / /mnt/Iceberg/private rw,relatime shared:82 - zfs Iceberg/private rw,xattr,nfs4acl,caseinsensitive
210 147 0:88 / /mnt/Iceberg/private/.zfs/snapshot/cloud_sync-1-20261222080005 rw,relatime shared:90 - zfs Iceberg/private@cloud_sync-1-20261222080005 ro,xattr,nfs4acl,caseinsensitive
211 144 0:89 / /mnt/Iceberg/.zfs/snapshot/auto-daily-20261222 rw,relatime shared:91 - zfs Iceberg@auto-daily-20261222 ro,xattr
212 35 0:90 / /mnt/restore rw,relatime shared:92 - zfs Iceberg/private@auto-hourly ro,xattr
";
        let parsed = parse_mountinfo(truenas);
        assert_eq!(zfs_pool("Iceberg@auto-daily-20261222"), "Iceberg");
        assert!(!is_turned_readonly(&parsed[2]));
        assert!(!is_turned_readonly(&parsed[3]));
        assert!(!is_turned_readonly(&parsed[4]));

        let refs: Vec<&MountEntry> = parsed.iter().collect();
        let (found, on_demand, turned) = group_mounts(&refs, &[]);
        assert!(on_demand.is_empty());
        assert!(turned.is_empty());
        assert_eq!(found.len(), 1);
        let iceberg = &found[0];
        assert_eq!(iceberg.source, "Iceberg");
        assert_eq!(iceberg.mounts, vec!["/mnt/Iceberg", "/mnt/Iceberg/private"]);
        assert_eq!(iceberg.size_paths.len(), 2);
        assert!(iceberg.size_paths.contains(&"/mnt/Iceberg".to_string()));
        assert!(iceberg
            .size_paths
            .contains(&"/mnt/Iceberg/private".to_string()));

        // A real non-snapshot ZFS dataset turning read-only still triggers the flag.
        let bad = parse_mountinfo(
            "50 22 0:30 / /mnt/Iceberg rw,relatime - zfs Iceberg rw,xattr\n\
             56 50 0:35 / /mnt/Iceberg/bad rw,relatime - zfs Iceberg/bad ro,xattr\n",
        );
        assert!(is_turned_readonly(&bad[1]));
        let refs: Vec<&MountEntry> = bad.iter().collect();
        let (_, _, turned) = group_mounts(&refs, &[]);
        assert!(turned.contains("Iceberg"));
    }

    #[test]
    fn combines_zfs_dataset_sizes_into_pool_usage() {
        const GIB: u64 = 1024 * 1024 * 1024;
        const TIB: u64 = 1024 * GIB;
        let pool_avail = 5 * TIB + 800 * GIB;
        let samples = [
            // Root dataset looks nearly empty on its own.
            Sizes {
                total: 131_072 + pool_avail,
                used: 131_072,
                avail: pool_avail,
                inodes: 1000,
                inodes_free: 990,
            },
            // Populated child dataset.
            Sizes {
                total: 2 * TIB + pool_avail,
                used: 2 * TIB,
                avail: pool_avail,
                inodes: 5000,
                inodes_free: 4000,
            },
            // Child dataset with a smaller quota clamping its reported avail.
            Sizes {
                total: 100 * GIB,
                used: 40 * GIB,
                avail: 60 * GIB,
                inodes: 200,
                inodes_free: 100,
            },
        ];
        let got = combine_zfs_sizes(&samples);
        let expected_used = 131_072 + 2 * TIB + 40 * GIB;
        assert_eq!(got.used, expected_used);
        assert_eq!(got.avail, pool_avail);
        assert_eq!(got.total, expected_used + pool_avail);
        assert_eq!(got.inodes_free, 4000);
        assert_eq!(got.inodes, (10 + 1000 + 100) + 4000);
    }

    #[test]
    fn skips_system_trees() {
        assert!(skipped("/proc/sys/fs/binfmt_misc"));
        assert!(skipped("/run/user/1000/doc"));
        assert!(skipped("/mnt/.ix-apps/docker"));
        assert!(!skipped("/run/media/nate/usb"));
        assert!(!skipped("/home/nate/Rime"));
    }

    #[test]
    fn share_servers() {
        // cifs from a TrueNAS share, and NFS with and without addr=.
        assert_eq!(
            share_server(
                "//192.168.1.51/private",
                "rw,vers=3.1.1,cache=strict,addr=192.168.1.51,soft"
            )
            .as_deref(),
            Some("192.168.1.51")
        );
        assert_eq!(share_server("//rime/media", "rw").as_deref(), Some("rime"));
        assert_eq!(
            share_server("rime:/mnt/tank", "rw,vers=4.2").as_deref(),
            Some("rime")
        );
        assert_eq!(share_server("/dev/sda1", "rw"), None);
    }
}
