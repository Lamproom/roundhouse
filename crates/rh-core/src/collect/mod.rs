//! Collectors. Each one reads the kernel's own files (`/proc`, `/sys`) or a
//! library loaded at runtime (NVML), never a subprocess, so a sample costs
//! microseconds and the daemon stays out of its own top list.
//!
//! On systems without those files every collector comes back empty, which is
//! what macOS and Windows get until their collectors land.

pub mod apps;
pub mod audio;
pub mod conns;
pub mod cpu;
pub mod gpu;
pub mod health;
pub mod hwmon;
pub mod net;
pub mod path;
pub mod pipewire;
pub mod ports;
pub mod procfs;
pub mod storage;
pub mod stun;
pub mod tunnel;
pub mod units;
pub mod updates;

use crate::config::Config;
use crate::model::{AppUsage, Cpu, Disk, Host, Machine, Memory, Pressure, Snapshot};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Samples kept for sparklines.
pub const HISTORY: usize = 60;

/// Storage is re-read this often while the drawer is closed (it only feeds
/// the lamp then).
const STORAGE_IDLE: Duration = Duration::from_secs(30);

/// Storage is re-read this often while the drawer is open.
const STORAGE_OPEN: Duration = Duration::from_secs(4);

/// Ports are re-read this often while the drawer is open.
const PORTS_EVERY: Duration = Duration::from_secs(5);

pub(crate) fn push_hist(h: &mut VecDeque<f32>, v: f32) {
    if h.len() == HISTORY {
        h.pop_front();
    }
    h.push_back(v);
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
    /// The distribution's name, read once.
    os: Option<String>,
    mhz: Option<f32>,
    hwmon: hwmon::HwmonReader,
    gpus: gpu::GpuReader,
    net: net::NetReader,
    storage: storage::Storage,
    disks: Vec<Disk>,
    disks_at: Option<Instant>,
    arrays: Vec<crate::model::ArrayHealth>,
    oom: health::Oom,
    units: units::Watcher,
    updates: updates::Reader,
    apps: Vec<AppUsage>,
    ports: Vec<crate::model::Port>,
    ports_at: Option<Instant>,
    conns: conns::Tracker,
    net_apps: Vec<crate::model::NetApp>,
    cores: cpu::CoreReader,
    cpu_apps: cpu::Tracker,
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
            os: None,
            mhz: None,
            hwmon: hwmon::HwmonReader::default(),
            gpus: gpu::GpuReader::default(),
            net: net::NetReader::default(),
            storage: storage::Storage::default(),
            disks: vec![],
            disks_at: None,
            arrays: vec![],
            oom: health::Oom::default(),
            units: units::Watcher::default(),
            updates: updates::Reader::default(),
            apps: vec![],
            ports: vec![],
            ports_at: None,
            conns: conns::Tracker::default(),
            net_apps: vec![],
            cores: cpu::CoreReader::default(),
            cpu_apps: cpu::Tracker::default(),
            cpu_hot: false,
            was_open: false,
            throttle_count: None,
            pipewire: pipewire::Watcher::default(),
            path: path::Prober::default(),
            watch_audio: false,
            times: VecDeque::with_capacity(HISTORY),
        }
    }

    /// Takes one sample. `open` is true while the drawer is open: it probes
    /// the way out more often, watches PipeWire and may ask for the public
    /// address. `deep` (always on while open) adds memory, CPU and network by
    /// app, ports and clock speeds, and refreshes storage every time.
    pub fn sample(&mut self, open: bool, deep: bool, cfg: &Config) -> Snapshot {
        let deep = deep || open;
        let refresh = open && !self.was_open;
        self.was_open = open;
        let storage_due = refresh
            || (deep && !open)
            || self
                .disks_at
                .is_none_or(|t| t.elapsed() >= if open { STORAGE_OPEN } else { STORAGE_IDLE });
        let want_fans = deep || self.watch_audio;
        let host = Host {
            name: read_trim("/proc/sys/kernel/hostname").unwrap_or_else(|| "localhost".into()),
            os: self
                .os
                .get_or_insert_with(|| {
                    read("/etc/os-release")
                        .map(|t| procfs::os_name(&t))
                        .unwrap_or_default()
                })
                .clone(),
            kernel: read_trim("/proc/sys/kernel/osrelease").unwrap_or_default(),
            uptime: read("/proc/uptime")
                .and_then(|t| t.split_whitespace().next().and_then(|v| v.parse().ok()))
                .unwrap_or_default(),
        };

        // CPU
        let mut usage = 0.0;
        let had_prev_cpu = self.prev_cpu.is_some();
        let stat = read("/proc/stat").unwrap_or_default();
        if let Some(cur) = procfs::parse_stat(&stat) {
            if let Some(prev) = self.prev_cpu {
                usage = procfs::usage(prev, cur);
                push_hist(&mut self.cpu_hist, usage);
            }
            self.prev_cpu = Some(cur);
        }
        let cores = if deep {
            self.cores.sample(&stat)
        } else {
            self.cores.reset();
            vec![]
        };
        if self.cpu_model.is_none() || deep {
            if let Some(info) = read("/proc/cpuinfo") {
                let (model, threads, mhz) = procfs::cpu_info(&info);
                self.cpu_model = Some((model, threads));
                self.mhz = mhz;
            }
        }
        // Intel counts each time the package slowed itself for heat.
        let count =
            read_trim("/sys/devices/system/cpu/cpu0/thermal_throttle/package_throttle_count")
                .and_then(|v| v.parse::<u64>().ok());
        let throttling = matches!((self.throttle_count, count), (Some(a), Some(b)) if b > a);
        self.throttle_count = count;
        let temps = self.hwmon.sample(hwmon::ScanOpts {
            drives: storage_due,
            fans: want_fans,
            refresh,
        });
        let (model, threads) = self.cpu_model.clone().unwrap_or_default();
        if let Some(r) = temps.cpu {
            push_hist(&mut self.cpu_temp_hist, r.temp);
        }
        let cpu = Cpu {
            temp_limit: temps
                .cpu
                .and_then(|r| r.limit.or_else(|| hwmon::amd_tjmax(&model))),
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
        let mi = read("/proc/meminfo")
            .map(|t| procfs::parse_meminfo(&t))
            .unwrap_or_default();
        let memory = Memory {
            total: mi.total,
            available: mi.available,
            swap_total: mi.swap_total,
            swap_used: mi.swap_total.saturating_sub(mi.swap_free),
            history: vec![],
        };
        push_hist(&mut self.mem_hist, memory.used_pct());
        let memory = Memory {
            history: self.mem_hist.iter().copied().collect(),
            ..memory
        };

        let mut pressure = Pressure {
            cpu: read("/proc/pressure/cpu").and_then(|t| procfs::parse_psi(&t)),
            memory: read("/proc/pressure/memory").and_then(|t| procfs::parse_psi(&t)),
            io: read("/proc/pressure/io").and_then(|t| procfs::parse_psi(&t)),
            history: vec![],
        };
        if let Some((_, worst)) = pressure.worst() {
            push_hist(&mut self.psi_hist, worst);
        }
        pressure.history = self.psi_hist.iter().copied().collect();

        let gpus = self.gpus.sample(&temps, deep, want_fans, refresh);
        let stun = if cfg.network.public_ip {
            cfg.network.stun.clone()
        } else {
            vec![]
        };
        let mut network = self.net.sample(open, deep, &stun);
        let plan = path::Plan {
            internet: cfg.network.internet_check,
            host: cfg.network.probe_host.clone(),
            name: cfg.network.probe_name.clone(),
        };
        let (probed, route, [gateway, internet, dns], tailscale) = self.path.sample(open, plan);
        network.probed = probed;
        network.tailscale = tailscale;
        network.route = route;
        network.gateway = gateway;
        network.internet = internet;
        network.dns = dns;

        // Storage: on open and every 4 s while open, every 30 s for the lamp otherwise.
        if storage_due {
            self.disks = self.storage.sample(&cfg.storage.hide, &temps.drives);
            self.arrays = health::arrays("/sys".as_ref(), "/proc".as_ref());
            self.disks_at = Some(Instant::now());
        }
        // When deep, one /proc walk serves memory and CPU by app. When !deep
        // and hot, try cgroup-first attribution before falling back to /proc.
        let (cpu_apps, procs) = if deep {
            let procs = apps::walk();
            (self.cpu_apps.sample(&procs), procs)
        } else if hot {
            let apps = match self.cpu_apps.sample_cgroup_first(total_busy_cores) {
                Some(apps) => apps,
                None => {
                    let procs = apps::walk();
                    self.cpu_apps.sample(&procs)
                }
            };
            (apps, vec![])
        } else {
            (vec![], vec![])
        };
        if deep {
            self.apps = apps::sample(&procs, 8);
            // The socket list is cheap; walking every process's sockets to
            // find their owners is not, so the tracker does that only every
            // few seconds (sooner while a new connection is busy), and the
            // ports share its answer.
            self.net_apps = self.conns.sample();
            if self.ports_at.is_none_or(|t| t.elapsed() >= PORTS_EVERY) {
                self.ports = ports::scan(self.conns.owners(PORTS_EVERY));
                self.ports_at = Some(Instant::now());
            }
        }

        let mut audio = if deep || cfg.session.auto {
            audio::scan()
        } else {
            crate::model::Audio::default()
        };
        audio.graph = self.pipewire.sample(open || self.watch_audio);

        let (oom_kills, oom_total) = self.oom.sample();
        let units = if cfg.lamp.units {
            self.units.sample(open)
        } else {
            units::UnitsReading::default()
        };

        let updates = self.updates.sample(&host.kernel, deep);

        let now = crate::now();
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
                },
                times: self.times.iter().copied().collect(),
                fans: temps
                    .fans
                    .iter()
                    .map(|(name, rpm)| crate::model::Fan {
                        name: name.clone(),
                        rpm: *rpm,
                    })
                    .collect(),
            },
            disks: self.disks.clone(),
            apps: if deep { self.apps.clone() } else { vec![] },
            audio,
            ports: if deep { self.ports.clone() } else { vec![] },
            net_apps: if deep { self.net_apps.clone() } else { vec![] },
            cpu_apps,
            updates,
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
