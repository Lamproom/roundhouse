//! Collectors. Each one reads the kernel's own files (`/proc`, `/sys`) or a
//! library loaded at runtime (NVML), never a subprocess, so a sample costs
//! microseconds and the daemon stays out of its own top list. `crashes` is
//! the exception: what it needs is in the journal, so a helper thread asks
//! systemd's own programs once a minute, outside every sample.
//!
//! On systems without those files every collector comes back empty, which is
//! what macOS and Windows get until their collectors land.

pub mod apps;
pub mod audio;
pub mod conns;
pub mod cpu;
pub mod crashes;
pub mod gpu;
pub mod health;
pub mod hwmon;
pub mod io;
pub mod net;
pub mod path;
pub mod pipewire;
pub mod ports;
pub mod procfs;
pub mod session_boot;
pub mod smart;
pub mod space;
pub mod storage;
pub mod stun;
pub mod tunnel;
pub mod units;
pub mod updates;

use crate::config::Config;
use crate::model::{Cpu, Disk, Host, Machine, Memory, Pressure, Snapshot};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

/// Samples kept for sparklines.
pub const HISTORY: usize = 60;

/// Storage is re-read this often while the drawer is closed (it only feeds
/// the lamp then).
const STORAGE_IDLE: Duration = Duration::from_secs(30);

/// Storage is re-read this often while the drawer is open.
const STORAGE_OPEN: Duration = Duration::from_secs(4);

/// How often what only another tab shows is collected while the drawer is
/// open: rarely enough to be cheap, often enough that the rates never start
/// over (they do after 6 s for the CPU and 3 s for the network) and the other
/// tab is never empty.
const APPS_BEHIND: Duration = Duration::from_millis(3900);
const NET_BEHIND: Duration = Duration::from_millis(1900);

/// Ports are re-read this often while the drawer is open.
const PORTS_EVERY: Duration = Duration::from_secs(5);

#[inline]
pub(crate) fn push_hist(h: &mut VecDeque<f32>, v: f32) {
    if h.len() == HISTORY {
        h.pop_front();
    }
    h.push_back(v);
}

#[inline]
fn push_hist_1(h: &mut VecDeque<f32>, v: f32) {
    if h.len() == HISTORY {
        h.pop_front();
    }
    let rounded = if v.is_finite() {
        (v * 10.0).round() / 10.0
    } else {
        v
    };
    h.push_back(rounded);
}

#[inline]
fn push_hist_2(h: &mut VecDeque<f32>, v: f32) {
    if h.len() == HISTORY {
        h.pop_front();
    }
    let rounded = if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        v
    };
    h.push_back(rounded);
}

/// Reads a small file directly into a caller-supplied stack buffer as raw bytes.
pub(crate) fn read_small_bytes(path: impl AsRef<Path>, buf: &mut [u8]) -> Option<&[u8]> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut used = 0;
    while used < buf.len() {
        match f.read(&mut buf[used..]) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(&buf[..used])
}

/// Reads a small UTF-8 file directly into a caller-supplied stack buffer.
pub(crate) fn read_small(path: impl AsRef<Path>, buf: &mut [u8]) -> Option<&str> {
    std::str::from_utf8(read_small_bytes(path, buf)?).ok()
}

/// Keeps a `/proc` `seq_file` open and re-reads from offset 0 into a reusable
/// buffer. Always uses `seek(0)` + `read_to_end` rather than `pread` because
/// Linux `seq_file` stops at one page on positioned reads.
#[derive(Debug, Default)]
pub(crate) struct ProcFile {
    file: Option<std::fs::File>,
}

impl ProcFile {
    pub(crate) fn read_into(&mut self, path: impl AsRef<Path>, buf: &mut Vec<u8>) -> bool {
        let p = path.as_ref();
        for attempt in 0..2 {
            let f = match &mut self.file {
                Some(f) => f,
                None => {
                    let Ok(opened) = std::fs::File::open(p) else {
                        return false;
                    };
                    self.file.insert(opened)
                }
            };
            buf.clear();
            if f.seek(SeekFrom::Start(0)).is_err() {
                self.file = None;
                if attempt == 1 {
                    return false;
                }
                continue;
            }
            let mut ok = true;
            let mut tmp = [0u8; 4096];
            loop {
                match f.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return true;
            }
            self.file = None;
            if attempt == 1 {
                return false;
            }
        }
        false
    }
}

#[cfg(unix)]
fn uname_info() -> (Option<String>, Option<String>) {
    // SAFETY: zeroed utsname is valid and uname only writes into it.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return (None, None);
    }
    // SAFETY: uname populates NUL-terminated C strings in nodename and release.
    let host = unsafe { std::ffi::CStr::from_ptr(u.nodename.as_ptr()) }.to_string_lossy();
    let rel = unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) }.to_string_lossy();
    let host = crate::printable_cow(host.trim());
    let rel = crate::printable_cow(rel.trim());
    (
        (!host.is_empty()).then(|| host.into_owned()),
        (!rel.is_empty()).then(|| rel.into_owned()),
    )
}

#[cfg(not(unix))]
fn uname_info() -> (Option<String>, Option<String>) {
    (None, None)
}

/// Seconds since the machine started, time asleep included; 0 where nothing
/// says.
#[cfg(target_os = "linux")]
pub fn uptime_secs() -> f64 {
    // SAFETY: zeroed timespec is valid; clock_gettime writes into it via vDSO.
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } == 0 {
        return ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9;
    }
    read("/proc/uptime")
        .and_then(|t| t.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
pub fn uptime_secs() -> f64 {
    read("/proc/uptime")
        .and_then(|t| t.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or_default()
}

#[cfg(unix)]
fn read_fd_u64(file: &std::fs::File) -> Option<u64> {
    use std::os::unix::fs::FileExt;
    let mut buf = [0u8; 32];
    let n = file.read_at(&mut buf, 0).ok()?;
    std::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

pub(crate) fn read(path: impl AsRef<std::path::Path>) -> Option<String> {
    // Lossy: one mount point or process name that is not UTF-8 (the kernel
    // cuts names at 15 bytes, mid-character) must not hide the rest.
    let bytes = std::fs::read(path).ok()?;
    Some(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

pub(crate) fn read_trim(path: impl AsRef<std::path::Path>) -> Option<String> {
    read(path)
        .map(|s| crate::printable(s.trim()))
        .filter(|s| !s.is_empty())
}

/// User and system time from `/proc/<pid>/stat`, in seconds. The name in
/// parentheses may hold spaces and parentheses of its own.
pub fn cpu_seconds(stat: &str) -> Option<f64> {
    let f: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks: u64 = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    // USER_HZ, which is 100 on every Linux architecture rh builds for.
    Some(ticks as f64 / 100.0)
}

/// Holds what one sample needs from the previous one: CPU counters, history
/// rings, the NVML handle and in-flight share probes.
pub struct Collector {
    prev_cpu: Option<procfs::CpuTimes>,
    cpu_hist: VecDeque<f32>,
    cpu_temp_hist: VecDeque<f32>,
    mem_hist: VecDeque<f32>,
    psi_hist: VecDeque<f32>,
    cpu_model: Option<(String, usize)>,
    amd_tjmax: Option<f32>,
    hostname: Option<String>,
    kernel: Option<String>,
    /// The distribution's name, read once.
    os: Option<String>,
    mhz: Option<f32>,
    stat_file: ProcFile,
    mem_file: ProcFile,
    psi_cpu_file: ProcFile,
    psi_mem_file: ProcFile,
    psi_io_file: ProcFile,
    cpuinfo_file: ProcFile,
    scratch: Vec<u8>,
    #[cfg(unix)]
    freq_files: Vec<std::fs::File>,
    #[cfg(unix)]
    freq_probed: bool,
    #[cfg(unix)]
    throttle_file: Option<std::fs::File>,
    #[cfg(unix)]
    throttle_missing: bool,
    hwmon: hwmon::HwmonReader,
    gpus: gpu::GpuReader,
    net: net::NetReader,
    storage: storage::Storage,
    disks: Vec<Disk>,
    drives: Vec<crate::model::DriveTemp>,
    disks_at: Option<Instant>,
    arrays: Vec<crate::model::ArrayHealth>,
    oom: health::Oom,
    crashes: crashes::Watcher,
    smart: smart::Reader,
    drive_health: Vec<crate::model::DriveHealth>,
    io: io::IoTracker,
    io_apps: Vec<crate::model::IoApp>,
    io_at: Option<Instant>,
    io_dirty: bool,
    growth: crate::storage_growth::Reader,
    storage_growth: Option<crate::model::StorageGrowth>,
    space: space::Watcher,
    units: units::Watcher,
    updates: updates::Reader,
    session_boot: session_boot::Reader,
    ports: Vec<crate::model::Port>,
    ports_at: Option<Instant>,
    /// The last lists by app, for the samples that skip them.
    last_cpu_apps: Vec<crate::model::CpuApp>,
    last_apps: Vec<crate::model::AppUsage>,
    apps_at: Option<Instant>,
    last_net_apps: Vec<crate::model::NetApp>,
    net_at: Option<Instant>,
    conns: conns::Tracker,
    audio: audio::AudioReader,
    cores: cpu::CoreReader,
    cpu_apps: cpu::Tracker,
    proc_walker: apps::ProcWalker,
    cpu_hot: bool,
    was_open: bool,
    /// When each recent sample was taken.
    times: VecDeque<f64>,
    /// Intel's package throttle count on the last sample.
    throttle_count: Option<u64>,
    pipewire: pipewire::Watcher,
    path: path::Prober,
    /// Watch PipeWire even with the drawer closed (a recording session).
    pub watch_audio: bool,
}

impl Default for Collector {
    fn default() -> Self {
        Self::new()
    }
}

impl Collector {
    pub fn new() -> Collector {
        Collector {
            prev_cpu: None,
            cpu_hist: VecDeque::with_capacity(HISTORY),
            cpu_temp_hist: VecDeque::with_capacity(HISTORY),
            mem_hist: VecDeque::with_capacity(HISTORY),
            psi_hist: VecDeque::with_capacity(HISTORY),
            cpu_model: None,
            amd_tjmax: None,
            hostname: None,
            kernel: None,
            os: None,
            mhz: None,
            stat_file: ProcFile::default(),
            mem_file: ProcFile::default(),
            psi_cpu_file: ProcFile::default(),
            psi_mem_file: ProcFile::default(),
            psi_io_file: ProcFile::default(),
            cpuinfo_file: ProcFile::default(),
            scratch: Vec::with_capacity(8192),
            #[cfg(unix)]
            freq_files: Vec::new(),
            #[cfg(unix)]
            freq_probed: false,
            #[cfg(unix)]
            throttle_file: None,
            #[cfg(unix)]
            throttle_missing: false,
            hwmon: hwmon::HwmonReader::default(),
            gpus: gpu::GpuReader::default(),
            net: net::NetReader::default(),
            storage: storage::Storage::default(),
            disks: vec![],
            drives: vec![],
            disks_at: None,
            arrays: vec![],
            oom: health::Oom::default(),
            crashes: crashes::Watcher::default(),
            smart: smart::Reader::default(),
            drive_health: vec![],
            io: io::IoTracker::default(),
            io_apps: vec![],
            io_at: None,
            io_dirty: false,
            growth: crate::storage_growth::Reader::default(),
            storage_growth: None,
            space: space::Watcher::default(),
            units: units::Watcher::default(),
            updates: updates::Reader::default(),
            session_boot: session_boot::Reader::new(),
            ports: vec![],
            ports_at: None,
            last_cpu_apps: vec![],
            last_apps: vec![],
            apps_at: None,
            last_net_apps: vec![],
            net_at: None,
            conns: conns::Tracker::default(),
            audio: audio::AudioReader::default(),
            cores: cpu::CoreReader::default(),
            cpu_apps: cpu::Tracker::default(),
            proc_walker: apps::ProcWalker::default(),
            cpu_hot: false,
            was_open: false,
            throttle_count: None,
            pipewire: pipewire::Watcher::default(),
            path: path::Prober::default(),
            watch_audio: false,
            times: VecDeque::with_capacity(HISTORY),
        }
    }

    fn read_mhz(&mut self) -> Option<f32> {
        #[cfg(unix)]
        {
            if !self.freq_probed {
                self.freq_probed = true;
                let max_cpu = self
                    .cpu_model
                    .as_ref()
                    .map(|(_, t)| (*t).max(64))
                    .unwrap_or(64);
                for i in 0..max_cpu {
                    let p = format!("/sys/devices/system/cpu/cpu{i}/cpufreq/scaling_cur_freq");
                    if let Ok(f) = std::fs::File::open(p) {
                        self.freq_files.push(f);
                    }
                }
            }
            if !self.freq_files.is_empty() {
                let mut sum = 0.0f64;
                let mut n = 0usize;
                for f in &self.freq_files {
                    if let Some(khz) = read_fd_u64(f) {
                        sum += khz as f64;
                        n += 1;
                    }
                }
                if n > 0 {
                    return Some((sum / n as f64 / 1000.0) as f32);
                }
            }
        }
        self.cpuinfo_file
            .read_into("/proc/cpuinfo", &mut self.scratch)
            .then(|| procfs::parse_cpu_mhz(&self.scratch))
            .flatten()
    }

    fn read_throttle_count(&mut self) -> Option<u64> {
        #[cfg(unix)]
        {
            const PATH: &str =
                "/sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_count";
            if self.throttle_missing {
                return None;
            }
            if self.throttle_file.is_none() {
                match std::fs::File::open(PATH) {
                    Ok(f) => self.throttle_file = Some(f),
                    Err(_) => {
                        self.throttle_missing = true;
                        return None;
                    }
                }
            }
            self.throttle_file.as_ref().and_then(read_fd_u64)
        }
        #[cfg(not(unix))]
        {
            let mut buf = [0u8; 32];
            read_small(
                "/sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_count",
                &mut buf,
            )
            .and_then(|v| v.trim().parse::<u64>().ok())
        }
    }

    /// Takes the latest `IoHistory` when new write deltas were recorded since
    /// the last call, so the daemon can persist it periodically and on exit.
    pub fn take_dirty_io_history(&mut self) -> Option<io::IoHistory> {
        if self.io_dirty {
            self.io_dirty = false;
            Some(self.io.history().clone())
        } else {
            None
        }
    }

    /// Takes one sample. `open` is true while the drawer is open: it probes
    /// the way out more often, watches PipeWire and may ask for the public
    /// address. `deep` (always on while open) adds memory, CPU and network by
    /// app, ports and clock speeds, and refreshes storage if older than 4 s.
    /// `tab` is the tab on show: the lists by app that it does not show are
    /// collected less often. Without one, everything is every time.
    pub fn sample(&mut self, open: bool, deep: bool, tab: Option<&str>, cfg: &Config) -> Snapshot {
        let deep = deep || open;
        let refresh = open && !self.was_open;
        self.was_open = open;
        let storage_due = refresh
            || self.disks_at.is_none_or(|t| {
                t.elapsed()
                    >= if open || deep {
                        STORAGE_OPEN
                    } else {
                        STORAGE_IDLE
                    }
            });
        let want_fans = deep || self.watch_audio;
        let (uh, uk) = uname_info();
        if self.kernel.is_none() {
            self.kernel = Some(
                uk.or_else(|| read_trim("/proc/sys/kernel/osrelease"))
                    .unwrap_or_default(),
            );
        }
        let host_name = uh.unwrap_or_else(|| {
            self.hostname
                .get_or_insert_with(|| {
                    read_trim("/proc/sys/kernel/hostname").unwrap_or_else(|| "localhost".into())
                })
                .clone()
        });
        let host = Host {
            name: host_name,
            os: self
                .os
                .get_or_insert_with(|| {
                    read("/etc/os-release")
                        .map(|t| procfs::os_name(&t))
                        .unwrap_or_default()
                })
                .clone(),
            kernel: self.kernel.clone().unwrap_or_default(),
            uptime: uptime_secs(),
        };

        // CPU
        let mut usage = 0.0;
        let had_prev_cpu = self.prev_cpu.is_some();
        let stat_ok = self.stat_file.read_into("/proc/stat", &mut self.scratch);
        let stat = if stat_ok {
            std::str::from_utf8(&self.scratch).unwrap_or("")
        } else {
            ""
        };
        if let Some(cur) = procfs::parse_stat(stat) {
            if let Some(prev) = self.prev_cpu {
                usage = procfs::usage(prev, cur);
                push_hist_1(&mut self.cpu_hist, usage);
            }
            self.prev_cpu = Some(cur);
        }
        let cores = if deep {
            self.cores.sample(stat)
        } else {
            self.cores.reset();
            vec![]
        };
        if self.cpu_model.is_none()
            && self
                .cpuinfo_file
                .read_into("/proc/cpuinfo", &mut self.scratch)
        {
            let info = String::from_utf8_lossy(&self.scratch);
            let (model, threads, mhz) = procfs::cpu_info(&info);
            self.amd_tjmax = hwmon::amd_tjmax(&model);
            self.cpu_model = Some((model, threads));
            self.mhz = mhz;
        }
        if deep {
            self.mhz = self.read_mhz().or(self.mhz);
        }
        // Intel counts each time the package slowed itself for heat.
        let count = self.read_throttle_count();
        let throttling = matches!((self.throttle_count, count), (Some(a), Some(b)) if b > a);
        self.throttle_count = count;
        let drives_prefetch = open
            && !storage_due
            && self
                .disks_at
                .is_some_and(|t| t.elapsed() + Duration::from_secs(1) >= STORAGE_OPEN);
        let temps = self.hwmon.sample(hwmon::ScanOpts {
            drives: storage_due,
            drives_prefetch,
            drives_sync: storage_due && !open,
            fans: want_fans,
            refresh,
        });
        let (model, threads) = self.cpu_model.clone().unwrap_or_default();
        if let Some(r) = temps.cpu {
            push_hist_1(&mut self.cpu_temp_hist, r.temp);
        }
        let cpu = Cpu {
            temp_limit: temps.cpu.and_then(|r| r.limit.or(self.amd_tjmax)),
            model,
            threads,
            usage,
            temp: temps.cpu.map(|r| r.temp),
            mhz: self.mhz,
            throttling,
            history: self.cpu_hist.iter().copied().collect(),
            temp_history: self.cpu_temp_hist.iter().copied().collect(),
            cores,
        };
        // Only run hot-CPU attribution once temp crosses `warn` (and stay on
        // through the lamp's release hysteresis), instead of always starting
        // at `warn - TEMP_MARGIN`.
        let warn = cfg.lamp.cpu_temp(cpu.temp_limit).warn;
        let hot = match cpu.temp {
            Some(t) if t >= warn => {
                self.cpu_hot = true;
                true
            }
            Some(t) if self.cpu_hot && t >= warn - crate::lamp::TEMP_MARGIN => true,
            _ => {
                self.cpu_hot = false;
                false
            }
        };
        let total_busy_cores = if had_prev_cpu {
            usage / 100.0 * cpu.threads.max(1) as f32
        } else {
            0.0
        };

        // Memory
        let mi = if self.mem_file.read_into("/proc/meminfo", &mut self.scratch) {
            procfs::parse_meminfo(std::str::from_utf8(&self.scratch).unwrap_or(""))
        } else {
            procfs::MemInfo::default()
        };
        let mut memory = Memory {
            total: mi.total,
            available: mi.available,
            swap_total: mi.swap_total,
            swap_used: mi.swap_total.saturating_sub(mi.swap_free),
            history: vec![],
        };
        push_hist_1(&mut self.mem_hist, memory.used_pct());
        memory.history = self.mem_hist.iter().copied().collect();

        let mut pressure = Pressure {
            cpu: self
                .psi_cpu_file
                .read_into("/proc/pressure/cpu", &mut self.scratch)
                .then(|| procfs::parse_psi(std::str::from_utf8(&self.scratch).unwrap_or("")))
                .flatten(),
            memory: self
                .psi_mem_file
                .read_into("/proc/pressure/memory", &mut self.scratch)
                .then(|| procfs::parse_psi(std::str::from_utf8(&self.scratch).unwrap_or("")))
                .flatten(),
            io: self
                .psi_io_file
                .read_into("/proc/pressure/io", &mut self.scratch)
                .then(|| procfs::parse_psi(std::str::from_utf8(&self.scratch).unwrap_or("")))
                .flatten(),
            history: vec![],
        };
        if let Some((_, worst)) = pressure.worst() {
            push_hist_2(&mut self.psi_hist, worst);
        }
        pressure.history = self.psi_hist.iter().copied().collect();

        let gpus = self.gpus.sample(&temps, deep, want_fans, refresh);
        let stun: &[String] = if cfg.network.public_ip {
            &cfg.network.stun
        } else {
            &[]
        };
        let mut network = self.net.sample(open, deep, stun);
        let (probed, route, [gateway, internet, dns], tailscale) = self.path.sample(
            open,
            cfg.network.internet_check,
            &cfg.network.probe_host,
            &cfg.network.probe_name,
        );
        network.probed = probed;
        network.tailscale = tailscale;
        network.route = route;
        network.gateway = gateway;
        network.internet = internet;
        network.dns = dns;

        let now = crate::now();
        let io_due = storage_due
            || self.io_at.is_none_or(|t| {
                t.elapsed()
                    >= if open || deep {
                        STORAGE_OPEN
                    } else {
                        STORAGE_IDLE
                    }
            });
        // Storage: on open and every 4 s while open, every 30 s for the lamp otherwise.
        if storage_due {
            self.disks = self.storage.sample(&cfg.storage.hide, &temps.drives);
            self.drives = temps
                .drives
                .iter()
                .map(|(name, r)| crate::model::DriveTemp {
                    name: name.clone(),
                    model: storage::model_of(name),
                    temp: r.temp,
                    limit: r.limit,
                })
                .collect();
            self.arrays = health::arrays("/sys".as_ref(), "/proc".as_ref());
            self.drive_health = self.smart.sample();
            self.storage_growth = self.growth.sample();
            self.disks_at = Some(Instant::now());
        }
        if !deep {
            // The next open starts from what is there then.
            self.apps_at = None;
            self.net_at = None;
        }
        // When deep, one unified /proc walk serves memory, CPU, network, and
        // I/O app attribution. When !deep and hot, try cgroup-first attribution.
        let (cpu_apps, apps, net_apps) = if deep {
            let due = |shown_on: &str, at: Option<Instant>, every: Duration| {
                tab.is_none_or(|t| t == shown_on) || at.is_none_or(|t| t.elapsed() >= every)
            };
            let apps_due = due("machine", self.apps_at, APPS_BEHIND);
            let net_due = due("network", self.net_at, NET_BEHIND);
            let ports_due = tab.is_none_or(|t| t == "ports") || self.ports_at.is_none();
            let ports_due = ports_due && self.ports_at.is_none_or(|t| t.elapsed() >= PORTS_EVERY);
            if apps_due || net_due || ports_due || io_due {
                let table = self.proc_walker.walk();
                if apps_due {
                    self.last_cpu_apps = self.cpu_apps.sample_table(&table);
                    self.last_apps = apps::sample_table(&table, 8);
                    self.apps_at = Some(Instant::now());
                }
                if net_due || ports_due {
                    let (net_apps, maybe_ports) =
                        self.conns.sample_with_procs_and_ports(&table, ports_due);
                    self.last_net_apps = net_apps;
                    self.net_at = Some(Instant::now());
                    if let Some(ports) = maybe_ports {
                        self.ports = ports;
                        self.ports_at = Some(Instant::now());
                    }
                }
                if io_due {
                    self.io_apps = self.io.sample_table(&table, now);
                    self.io_at = Some(Instant::now());
                    self.io_dirty = true;
                }
            }
            (
                self.last_cpu_apps.clone(),
                self.last_apps.clone(),
                self.last_net_apps.clone(),
            )
        } else {
            if io_due && cfg!(target_os = "linux") {
                let table = self.proc_walker.walk();
                self.io_apps = self.io.sample_table(&table, now);
                self.io_at = Some(Instant::now());
                self.io_dirty = true;
            }
            if hot {
                let apps = match self.cpu_apps.sample_cgroup_first(total_busy_cores) {
                    Some(apps) => apps,
                    None => {
                        let procs = apps::walk();
                        self.cpu_apps.sample(&procs)
                    }
                };
                (apps, vec![], vec![])
            } else {
                self.cpu_apps.release_idle_fds();
                (vec![], vec![], vec![])
            }
        };

        let mut audio = if deep || cfg.session.auto {
            self.audio.sample(deep, &cfg.session.cards)
        } else {
            crate::model::Audio::default()
        };
        audio.graph = self.pipewire.sample(open || self.watch_audio);

        let mut unread = self.gpus.unread().to_vec();
        if self.watch_audio && !self.pipewire.watching() {
            unread.push(crate::lamp::DROPOUTS.into());
        }

        let (oom_kills, oom_total) = self.oom.sample();
        let (oomd, crashes) = self.crashes.sample(
            &cfg.health.ignore_coredumps,
            &cfg.health.ignore_coredump_cgroups,
            now,
        );
        let units = if cfg.lamp.units {
            self.units.sample(open)
        } else {
            units::UnitsReading::default()
        };

        let updates = self.updates.sample(&host.kernel, deep);
        let boot_timeline = if deep {
            self.session_boot.sample()
        } else {
            None
        };

        let (reclaim, snapshots) = if deep {
            let shown = tab.is_none_or(|t| t == "storage");
            self.space.sample(shown, &cfg.storage.caches)
        } else {
            Default::default()
        };

        if self.times.len() == HISTORY {
            self.times.pop_front();
        }
        self.times.push_back(now);
        Snapshot {
            host,
            machine: Machine {
                cpu,
                memory,
                pressure,
                gpus,
                network,
                health: crate::model::Health {
                    oom_kills,
                    oom_total,
                    arrays: self.arrays.clone(),
                    units: units.units,
                    units_unwatched: units.unwatched,
                    units_system_stale: units.system_stale,
                    units_user_stale: units.user_stale,
                    oomd,
                    crashes,
                    smart: self.drive_health.clone(),
                },
                times: self.times.iter().copied().collect(),
                fans: temps
                    .fans
                    .into_iter()
                    .map(|(name, rpm)| crate::model::Fan { name, rpm })
                    .collect(),
                drives: self.drives.clone(),
                unread,
            },
            disks: self.disks.clone(),
            apps,
            audio,
            ports: if deep { self.ports.clone() } else { vec![] },
            net_apps,
            cpu_apps,
            updates,
            reclaim,
            snapshots,
            io_apps: if deep { self.io_apps.clone() } else { vec![] },
            storage_growth: self.storage_growth.clone(),
            boot_timeline,
            now,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_time() {
        let stat = "2148600 (rh (x) y) S 752 2148600 2148600 0 -1 4194304 1 0 0 0 20078 8000 0 0 20 0 5 0 1 1 1";
        assert_eq!(cpu_seconds(stat), Some(280.78));
    }

    #[test]
    fn a_name_that_is_not_utf8_hides_only_itself() {
        let p = std::env::temp_dir().join(format!("rh-lossy-{}", std::process::id()));
        std::fs::write(&p, b"one\n\xff\nthree\n").unwrap();
        let text = read(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(text.lines().count(), 3);
        assert!(text.starts_with("one\n") && text.ends_with("three\n"));
    }
}
