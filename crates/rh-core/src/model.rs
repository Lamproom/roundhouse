//! The snapshot the daemon publishes. Clients (drawer, bar module, CLI,
//! scripts) read it; only the daemon writes it.

use serde::{Deserialize, Serialize};

macro_rules! impl_str_deserialize {
    ($ty:ty, $expect:literal, $($pat:literal => $val:expr),+ $(, _ => $fallback:expr)?) => {
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> serde::de::Visitor<'de> for V {
                    type Value = $ty;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str($expect)
                    }
                    fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Self::Value, E> {
                        Ok(match s {
                            $($pat => $val,)+
                            $(_ => $fallback,)?
                        })
                    }
                }
                d.deserialize_str(V)
            }
        }
    };
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Snapshot {
    pub host: Host,
    pub machine: Machine,
    pub disks: Vec<Disk>,
    /// Memory by app, largest first. Filled while the drawer is open.
    pub apps: Vec<AppUsage>,
    pub lamp: Lamp,
    /// A config problem to show in the drawer.
    #[serde(default)]
    pub config_error: Option<String>,
    /// The recording session, while one is on.
    #[serde(default)]
    pub session: Option<Session>,
    #[serde(default)]
    pub audio: Audio,
    /// Other machines' lamps (`remote.hosts`).
    #[serde(default)]
    pub remotes: Vec<RemoteHost>,
    /// Listening ports, widest exposure first. Filled while the drawer is
    /// open.
    #[serde(default)]
    pub ports: Vec<Port>,
    /// Network traffic and peers by app, busiest first. Filled while the
    /// drawer is open.
    #[serde(default)]
    pub net_apps: Vec<NetApp>,
    /// CPU by app, busiest first by its smoothed load. Filled while the
    /// drawer is open, and while the CPU is hot enough to light the lamp.
    #[serde(default)]
    pub cpu_apps: Vec<CpuApp>,
    /// Pending updates and whether a reboot is due. Only the reboot is
    /// filled while the drawer is closed.
    #[serde(default)]
    pub updates: Updates,
    /// Space that can be had back: the trash, package and other caches.
    /// Filled while the drawer is open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reclaim: Vec<Reclaim>,
    /// Snapper's snapshots and the boot partition they fill. Filled while
    /// the drawer is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshots: Option<Snapshots>,
    /// Per-cgroup and Switchyard I/O write attribution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub io_apps: Vec<IoApp>,
    /// Persisted directory growth scan from `rh storage scan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_growth: Option<StorageGrowth>,
    /// Boot timeline written by `lamproom-session`, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_timeline: Option<BootTimeline>,
    /// Tablet's daemon answers, so link speeds and the default route are its
    /// to raise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tablet: bool,
    /// This host's lamp thresholds, so remote viewers match its gauges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<LampLimits>,
    /// Unix seconds when the sample was taken.
    pub now: f64,
}

impl Snapshot {
    /// Whether an audio dropout would be heard of right now.
    pub fn dropouts_watched(&self) -> bool {
        !self
            .machine
            .unread
            .iter()
            .any(|u| u == crate::lamp::DROPOUTS)
    }
}

/// Lamp thresholds carried on a snapshot so a remote viewer draws gauges
/// against the remote host's own limits.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LampLimits {
    pub disk_warn: f32,
    pub disk_act: f32,
    pub disk_ample_gb: f32,
    pub cpu_temp_warn: Option<f32>,
    pub cpu_temp_act: Option<f32>,
    pub gpu_temp_warn: Option<f32>,
    pub gpu_temp_act: Option<f32>,
    pub drive_temp_warn: Option<f32>,
    pub drive_temp_act: Option<f32>,
    pub mem_pressure_warn: f32,
    pub mem_pressure_act: f32,
    pub mem_free_act: f32,
    pub fan_loud_rpm: u32,
    pub fan_loud_pct: f32,
}

impl LampLimits {
    pub fn from_config(c: &crate::config::LampConfig) -> Self {
        Self {
            disk_warn: c.disk_warn,
            disk_act: c.disk_act,
            disk_ample_gb: c.disk_ample_gb,
            cpu_temp_warn: c.cpu_temp_warn,
            cpu_temp_act: c.cpu_temp_act,
            gpu_temp_warn: c.gpu_temp_warn,
            gpu_temp_act: c.gpu_temp_act,
            drive_temp_warn: c.drive_temp_warn,
            drive_temp_act: c.drive_temp_act,
            mem_pressure_warn: c.mem_pressure_warn,
            mem_pressure_act: c.mem_pressure_act,
            mem_free_act: c.mem_free_act,
            fan_loud_rpm: c.fan_loud_rpm,
            fan_loud_pct: c.fan_loud_pct,
        }
    }

    pub fn to_lamp_config(&self) -> crate::config::LampConfig {
        crate::config::LampConfig {
            disk_warn: self.disk_warn,
            disk_act: self.disk_act,
            disk_ample_gb: self.disk_ample_gb,
            cpu_temp_warn: self.cpu_temp_warn,
            cpu_temp_act: self.cpu_temp_act,
            gpu_temp_warn: self.gpu_temp_warn,
            gpu_temp_act: self.gpu_temp_act,
            drive_temp_warn: self.drive_temp_warn,
            drive_temp_act: self.drive_temp_act,
            mem_pressure_warn: self.mem_pressure_warn,
            mem_pressure_act: self.mem_pressure_act,
            mem_free_act: self.mem_free_act,
            fan_loud_rpm: self.fan_loud_rpm,
            fan_loud_pct: self.fan_loud_pct,
            ..crate::config::LampConfig::default()
        }
    }
}

impl Snapshot {
    /// The busiest Switchyard job at work, which a reboot would cut short.
    pub fn job(&self) -> Option<&str> {
        self.cpu_apps
            .iter()
            .find(|a| a.detail == "Switchyard" && !a.gone)
            .map(|a| a.name.as_str())
    }

    /// Whether a named Switchyard job is still present in `cpu_apps`.
    pub fn has_job(&self, name: &str) -> bool {
        self.cpu_apps
            .iter()
            .any(|a| a.detail == "Switchyard" && !a.gone && a.name == name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Host {
    pub name: String,
    pub os: String,
    pub kernel: String,
    pub uptime: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Machine {
    pub cpu: Cpu,
    pub memory: Memory,
    pub pressure: Pressure,
    pub gpus: Vec<Gpu>,
    #[serde(default)]
    pub network: Network,
    /// Damage the kernel or systemd already knows about.
    #[serde(default)]
    pub health: Health,
    /// Every spinning fan the board reports.
    #[serde(default)]
    pub fans: Vec<Fan>,
    /// Every drive that reports a temperature, mounted or not, including the
    /// members of a pool or an array.
    #[serde(default)]
    pub drives: Vec<DriveTemp>,
    /// What this machine has and gave no reading of on this sample (a GPU
    /// that stopped answering, audio dropouts during a session).
    #[serde(default)]
    pub unread: Vec<String>,
    /// When each recent sample was taken (Unix seconds), oldest first. Every
    /// `history` series ends at the same sample as this list, so sparklines
    /// can be drawn against time: samples come every 5 s while the drawer is
    /// closed and every second while it is open.
    #[serde(default)]
    pub times: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Health {
    /// Processes the kernel killed for memory in the last ten minutes.
    pub oom_kills: u64,
    /// OOM kills since the machine started, by the kernel's own count.
    pub oom_total: u64,
    /// Arrays and pools that are not well.
    pub arrays: Vec<ArrayHealth>,
    /// Failed systemd units (not one-offs from `systemd-run`).
    pub units: Vec<FailedUnit>,
    /// Systemd unit watcher failed repeatedly and stopped watching.
    pub units_unwatched: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub units_system_stale: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub units_user_stale: bool,
    /// Units systemd-oomd killed for memory in the last ten minutes, newest
    /// first. The kernel does not count these in `oom_kills`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub oomd: Vec<OomdKill>,
    /// Programs that crashed in the last day, newest first, less the ones
    /// `health.ignore_coredumps` leaves out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub crashes: Vec<Crash>,
    /// Every NVMe and SATA drive's own account of its health.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub smart: Vec<DriveHealth>,
}

/// A unit systemd-oomd killed because memory ran short.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct OomdKill {
    /// `app-com.google.Chrome-910.scope`.
    pub unit: String,
    /// The user manager's, rather than the system's.
    pub user: bool,
    /// Unix seconds of the latest kill.
    pub at: f64,
    /// Kills of this unit in the last ten minutes.
    pub times: u64,
}

/// One program that dumped core.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Crash {
    /// The program's path; empty when systemd did not record one.
    pub exe: String,
    /// The signal that ended it the last time: 11 is SIGSEGV.
    pub signal: i32,
    /// Its process id the last time, for `coredumpctl info`.
    pub pid: u32,
    /// Unix seconds of the latest crash.
    pub at: f64,
    /// Crashes in the last day.
    pub times: u64,
}

impl Crash {
    /// The program's name, without its directory.
    pub fn name(&self) -> &str {
        match self.exe.rsplit('/').next() {
            Some(n) if !n.is_empty() => n,
            _ => "a program",
        }
    }

    pub fn signal_name(&self) -> String {
        match self.signal {
            4 => "SIGILL",
            5 => "SIGTRAP",
            6 => "SIGABRT",
            7 => "SIGBUS",
            8 => "SIGFPE",
            11 => "SIGSEGV",
            31 => "SIGSYS",
            n => return format!("signal {n}"),
        }
        .into()
    }
}

/// What a drive says about its own health (SMART), from the last
/// `rh smart check`, and its controller's state right now.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DriveHealth {
    /// Its block device: `nvme0n1`, `sda`.
    pub name: String,
    /// Stable hardware id (wwid/eui) matching `smart-history.json`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub model: Option<String>,
    /// Unix seconds when SMART was read; 0 for never.
    pub at: f64,
    /// The drive says it is failing, and why, when it says.
    pub failing: bool,
    pub why: String,
    /// Percent of its rated writes used; may pass 100.
    pub wear: Option<f32>,
    /// Spare blocks left, in percent, and the drive's own low-water mark.
    pub spare: Option<f32>,
    pub spare_min: Option<f32>,
    /// Data the drive could not read back or had to move off bad sectors.
    pub media_errors: Option<u64>,
    /// Raw NVMe data units written/read (each unit is 512,000 bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_units_written: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_units_read: Option<u64>,
    /// Total bytes written/read derived from SMART counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_written: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    /// Estimated daily write rate (bytes/day) from `smart-history.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_rate_day: Option<f64>,
    /// Total bytes written over the last 7 days from `smart-history.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_delta_7d: Option<u64>,
    /// Number of distinct calendar days recorded in `smart-history.json`.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub history_days: u32,
    /// °C when SMART was read.
    pub temp: Option<f32>,
    pub hours: Option<u64>,
    /// The kernel gave up on its controller (NVMe `state` is `dead`).
    pub dead: bool,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

impl DriveHealth {
    /// "healthy, 5% worn, 100% spare blocks left, no media errors".
    pub fn sentence(&self) -> String {
        let mut out = vec![];
        if self.dead {
            out.push("the kernel lost contact with it".to_string());
        } else if self.at == 0.0 {
            return "not read yet (`rh smart check` reads it)".into();
        }
        if self.failing {
            out.push(match self.why.as_str() {
                "" => "FAILING, by its own account".into(),
                why => format!("FAILING: {why}"),
            });
        } else if !self.dead {
            out.push("healthy".into());
        }
        if let Some(w) = self.wear {
            out.push(format!("{w:.0}% worn"));
        }
        if let Some(s) = self.spare {
            out.push(format!("{s:.0}% spare blocks left"));
        }
        match self.media_errors {
            Some(0) => out.push("no media errors".into()),
            Some(1) => out.push("1 media error".into()),
            Some(n) => out.push(format!("{n} media errors")),
            None => {}
        }
        out.join(", ")
    }
}

/// A directory whose contents can be had back.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Reclaim {
    /// "trash", "packages" (pacman's cache) or "cache".
    pub kind: String,
    pub path: String,
    /// Bytes on disk.
    pub bytes: u64,
    /// Things in it, at the top level: trashed items, packages.
    pub items: u64,
    /// Part of it could not be read, so there is at least this much.
    pub partial: bool,
}

/// One app or cgroup's disk I/O attribution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct IoApp {
    pub name: String,
    /// Group kind: "Switchyard", "app", "service", "scope", "container", "process".
    pub detail: String,
    /// Smoothed write rate in bytes/second.
    pub write_bps: f64,
    /// Smoothed read rate in bytes/second.
    pub read_bps: f64,
    /// Cumulative bytes written over the rolling 24h window.
    pub written_24h: u64,
    /// Cumulative bytes written over the rolling 7d window.
    pub written_7d: u64,
    /// True when read directly from cgroup `io.stat`; false when summed from `/proc/<pid>/io`.
    pub from_cgroup: bool,
    pub procs: usize,
}

/// One child directory measured under a watched root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DirChild {
    pub name: String,
    pub path: String,
    pub bytes: u64,
    pub delta_24h: Option<i64>,
    pub partial: bool,
}

/// One watched directory's current size and multi-day growth.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DirGrowth {
    pub path: String,
    pub label: String,
    pub bytes: u64,
    pub delta_24h: Option<i64>,
    pub delta_7d: Option<i64>,
    pub partial: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top_children: Vec<DirChild>,
}

/// Latest directory growth snapshot read from `storage-growth.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct StorageGrowth {
    pub scanned_at: f64,
    pub dirs: Vec<DirGrowth>,
}

/// Snapper's configs, and the boot partition their boot entries fill.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Snapshots {
    pub configs: Vec<SnapperConfig>,
    /// limine-snapper-sync's settings and state, where it is installed.
    pub limine: Option<LimineSync>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct SnapperConfig {
    pub name: String,
    /// What it snapshots; empty when its config is not ours to read.
    pub subvolume: String,
    /// `None` when its `.snapshots` is not ours to read.
    pub count: Option<u64>,
    /// Unix seconds when the newest was taken.
    pub newest: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LimineSync {
    /// The boot partition's mount point, and its size and use in bytes; 0
    /// when it is not mounted.
    pub boot: String,
    pub total: u64,
    pub used: u64,
    /// Past this much use, in percent, it drops snapshot boot entries.
    pub limit: f32,
    /// The service: systemd's `active`, `inactive`, `failed`; empty when
    /// systemd did not answer.
    pub state: String,
    /// Snapper tells it about each snapshot, so it is fine when the service
    /// is not running.
    pub plugin: bool,
}

/// One drive's temperature.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DriveTemp {
    /// Its block device: `nvme0n1`, `sda`.
    pub name: String,
    pub model: Option<String>,
    pub temp: f32,
    /// Where it starts to throttle, as it reports it.
    pub limit: Option<f32>,
}

/// An md array, btrfs filesystem or ZFS pool that is not well.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ArrayHealth {
    /// The lamp's key for it: `array:md0`.
    pub key: String,
    pub level: Level,
    /// Severity rank within `level` (e.g. missing disks, pool state).
    pub rank: u64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct FailedUnit {
    /// `nginx.service`.
    pub name: String,
    /// Its description.
    pub about: String,
    /// The user manager's, rather than the system's.
    pub user: bool,
}

/// What an update needs from you, on machines with pacman.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Updates {
    /// This machine's packages are pacman's.
    pub supported: bool,
    /// Unix seconds when the repositories were last asked; 0 for never.
    pub checked: f64,
    /// What the last check could not read.
    pub errors: Vec<String>,
    /// What is still to install.
    pub pending: Vec<Update>,
    /// Arch news since the last upgrade, newest first.
    pub news: Vec<News>,
    /// Config files an update left to merge.
    pub merge: Vec<String>,
    /// The last full upgrade.
    pub last: Option<Upgrade>,
    pub reboot: Option<Reboot>,
    /// The update run under way, or the last one (`rh updates run`).
    pub run: Option<UpdateRun>,
    /// What the pending updates fix: only those still pending.
    pub security: crate::security::Checked,
    /// Firmware fwupd has an update for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub firmware: Vec<Firmware>,
    /// Orphan packages reported by `pacman -Qdtq` on the last check.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub orphans: Vec<String>,
}

/// One device with newer firmware.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Firmware {
    /// "UEFI dbx".
    pub device: String,
    pub old: String,
    pub new: String,
    /// What the release is, in its vendor's words.
    pub summary: String,
    /// "low", "medium", "high", "critical", or empty.
    pub urgency: String,
    /// Installing it ends in a reboot.
    pub reboot: bool,
}

/// One `rh updates run`: your update command in a terminal, watched.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct UpdateRun {
    pub state: RunState,
    /// Unix seconds when the run was asked for.
    pub asked: f64,
    /// When the command started; 0 while it is queued.
    pub began: f64,
    /// When it ended; 0 while it goes on.
    pub ended: f64,
    /// What a queued run waits for: "Picture Disc", "03:00".
    pub after: String,
    /// The command, as configured.
    pub command: String,
    /// The step it is on, or was on when it ended (topgrade's headings).
    pub step: String,
    /// Steps topgrade's summary says failed.
    pub failed: Vec<String>,
    /// Headings seen after topgrade's Summary (post-commands print no result).
    pub after_summary: Vec<String>,
    /// While it waits: the question on screen.
    pub asks: String,
    /// Since when it has waited.
    pub waiting_since: f64,
    /// Exit code; none while it runs or when a signal ended it.
    pub code: Option<i32>,
    /// The watching process, and its start time in clock ticks, so a pid
    /// reused after the window closed is not taken for it.
    pub pid: u32,
    pub pid_start: u64,
    /// Its terminal window's class, when Roundhouse opened the terminal.
    pub window: String,
    /// Where everything it printed is kept.
    pub log: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    /// Waiting for a Switchyard job or a time.
    Queued,
    #[default]
    Running,
    /// Stopped at a question.
    Waiting,
    Finished,
    Failed,
    /// Its window closed, or it was killed, before the command ended.
    Stopped,
}

// A state from a newer runner reads as running.
impl_str_deserialize!(
    RunState,
    "a run state",
    "queued" => RunState::Queued,
    "waiting" => RunState::Waiting,
    "finished" => RunState::Finished,
    "failed" => RunState::Failed,
    "stopped" => RunState::Stopped,
    _ => RunState::Running
);

impl RunState {
    /// Still going: queued, running or waiting.
    pub fn live(self) -> bool {
        matches!(
            self,
            RunState::Queued | RunState::Running | RunState::Waiting
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Update {
    pub name: String,
    pub old: String,
    pub new: String,
    pub aur: bool,
    pub group: UpdateGroup,
    /// Installing it leaves the machine waiting for a reboot.
    pub reboot: bool,
    /// Its leading version number went up.
    pub big: bool,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum UpdateGroup {
    /// A new version of an app or a library.
    #[default]
    Changed,
    /// The same version, packaged again.
    Rebuild,
    /// The kernel and the NVIDIA driver.
    Boot,
}

// A group from a newer daemon reads as a changed package.
impl_str_deserialize!(
    UpdateGroup,
    "an update group",
    "rebuild" => UpdateGroup::Rebuild,
    "boot" => UpdateGroup::Boot,
    _ => UpdateGroup::Changed
);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct News {
    pub title: String,
    pub link: String,
    /// Unix seconds.
    pub at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Upgrade {
    /// Unix seconds when it finished.
    pub at: f64,
    pub packages: usize,
}

/// The machine runs something an upgrade replaced.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Reboot {
    /// "kernel" or "nvidia".
    pub what: String,
    pub running: String,
    pub installed: String,
    /// Unix seconds when it was replaced; 0 when unknown.
    pub since: f64,
}

impl Reboot {
    /// What runs, what is installed, and what that breaks.
    pub fn text(&self) -> String {
        let (name, breaks) = match self.what.as_str() {
            "nvidia" => ("NVIDIA driver", "New apps may not get the GPU"),
            _ => ("Linux", "New USB devices may not work"),
        };
        format!(
            "{name} {} is running and {} is installed. {breaks} until you reboot.",
            self.running, self.installed
        )
    }
}

/// Throughput summed over the interfaces backed by real devices.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Network {
    /// Interfaces that are up.
    pub interfaces: Vec<String>,
    /// Bytes per second.
    pub down: f64,
    pub up: f64,
    pub down_history: Vec<f32>,
    pub up_history: Vec<f32>,
    /// Only when `network.public_ip` is on: the IPv4 address STUN servers see.
    pub public_ip: Option<String>,
    /// The IPv6 address, when there is IPv6 to the internet.
    #[serde(default)]
    pub public_ipv6: Option<String>,
    /// Two STUN servers saw the same port: the NAT keeps one mapping per
    /// socket rather than one per destination.
    #[serde(default)]
    pub nat_keeps_port: Option<bool>,
    /// Each interface backed by a device, up or down.
    #[serde(default)]
    pub links: Vec<Link>,
    /// VPN and tunnel interfaces (WireGuard, tun, PPP). Their traffic also
    /// crosses a real link, so it is not in `down`/`up`.
    #[serde(default)]
    pub tunnels: Vec<Tunnel>,
    /// Tailscale's own view, while tailscaled runs.
    #[serde(default)]
    pub tailscale: Option<Tailscale>,
    /// The default route, when there is one.
    #[serde(default)]
    pub route: Option<Route>,
    /// The probes have run at least once, so a missing route means there is
    /// none rather than that nobody has looked yet.
    #[serde(default)]
    pub probed: bool,
    /// The router, answering ICMP echo.
    #[serde(default)]
    pub gateway: Option<Reach>,
    /// An outside address (`network.internet_check`).
    #[serde(default)]
    pub internet: Option<Reach>,
    /// A DNS lookup through the system resolver (`network.internet_check`).
    #[serde(default)]
    pub dns: Option<Reach>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Tunnel {
    pub name: String,
    /// WireGuard, Tailscale, tun or PPP.
    pub kind: String,
    pub up: bool,
    /// Its addresses, link-local left out.
    pub addresses: Vec<String>,
    /// Bytes per second through the tunnel.
    pub down: f64,
    pub up_rate: f64,
    /// Whether traffic to the internet leaves through it; false is a split
    /// tunnel, with only its own networks behind it. `None` when the kernel
    /// cannot say (no address, no route out).
    #[serde(default)]
    pub way_out: Option<bool>,
}

impl Tunnel {
    /// "VPN for its own networks only · 100.96.8.124": what it is for, so a
    /// quiet split tunnel does not read as the way out with no traffic.
    pub fn text(&self) -> String {
        // A tun with an address is somebody's VPN; one without may be a
        // virtual machine's tap.
        let kind = match self.kind.as_str() {
            "tun" if !self.addresses.is_empty() => "VPN",
            k => k,
        };
        let role = match self.way_out.filter(|_| self.up) {
            Some(true) => ", the way out",
            Some(false) => " for its own networks only",
            None => "",
        };
        match self.addresses.first() {
            Some(a) => format!("{kind}{role} · {a}"),
            None => format!("{kind}{role}"),
        }
    }

    /// Nothing is moving through it.
    pub fn idle(&self) -> bool {
        self.down < 1.0 && self.up_rate < 1.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Tailscale {
    /// tailscaled's BackendState: Running, Stopped, NeedsLogin, Starting.
    pub state: String,
    pub online: bool,
    pub ips: Vec<String>,
    pub peers: usize,
    pub peers_online: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Route {
    pub iface: String,
    /// The router's address; empty when the route goes straight onto its
    /// link (PPP).
    pub gateway: String,
    /// IPv4 has a default route.
    #[serde(default = "yes")]
    pub ipv4: bool,
    /// IPv6 has a default route too.
    pub ipv6: bool,
}

fn yes() -> bool {
    true
}

impl Route {
    /// "via 192.168.1.1 on eno1", or "straight onto ppp0".
    pub fn text(&self) -> String {
        if self.gateway.is_empty() {
            format!("straight onto {}", self.iface)
        } else {
            format!("via {} on {}", self.gateway, self.iface)
        }
    }

    pub fn families(&self) -> &'static str {
        match (self.ipv4, self.ipv6) {
            (true, true) => "IPv4 and IPv6",
            (false, true) => "IPv6 only",
            _ => "IPv4 only",
        }
    }
}

/// One reachability probe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Reach {
    /// What was asked: an address or a name.
    pub target: String,
    /// False after two misses in a row.
    pub ok: bool,
    /// The last answer's round trip.
    pub ms: Option<f32>,
    /// Misses in a row.
    pub misses: u32,
    /// It has answered at least once. A router that never answers ping is
    /// one that blocks it, not one that is down.
    #[serde(default)]
    pub ever: bool,
}

/// One network interface backed by a device (`eno1`, `wlp8s0`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Link {
    pub name: String,
    pub up: bool,
    /// Negotiated speed in Mb/s (wired links).
    pub speed: Option<u32>,
    /// The fastest speed this link has negotiated since it was plugged in.
    pub best_speed: Option<u32>,
    /// Bytes per second.
    pub down: f64,
    pub up_rate: f64,
    /// Receive and transmit errors in the last minute (bad frames, not the
    /// drops every LAN has).
    pub errors_minute: u64,
    /// Times the link went down and up in the last minute.
    pub flaps_minute: u64,
    /// Wi-Fi signal in dBm, for wireless links.
    pub signal_dbm: Option<f32>,
    pub wireless: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Cpu {
    pub model: String,
    pub threads: usize,
    /// Percent busy across all threads since the last sample.
    pub usage: f32,
    pub temp: Option<f32>,
    /// The temperature where the CPU throttles (TjMax), when known.
    #[serde(default)]
    pub temp_limit: Option<f32>,
    pub mhz: Option<f32>,
    /// The CPU reported thermal throttling since the last sample (Intel's
    /// `thermal_throttle` counters; AMD reports none).
    #[serde(default)]
    pub throttling: bool,
    /// Recent usage, oldest first.
    pub history: Vec<f32>,
    /// Recent temperatures, oldest first, ending at this sample: the
    /// drawer's gauge shows their low and high.
    #[serde(default)]
    pub temp_history: Vec<f32>,
    /// Each physical core and the load on its threads since the last
    /// sample, in core order.
    #[serde(default)]
    pub cores: Vec<Core>,
}

/// One physical core.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Core {
    pub threads: Vec<ThreadLoad>,
    /// The desktop's apps may not run here: the user manager's cpuset
    /// leaves the core out (kept for the compositor).
    #[serde(default)]
    pub fenced: bool,
}

/// One hardware thread's load since the last sample.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
pub struct ThreadLoad {
    /// Its number (`cpuN` in `/proc/stat`).
    pub cpu: usize,
    /// Percent busy.
    pub busy: f32,
    /// Percent busy with work at nice: part of `busy`.
    pub nice: f32,
}

/// One app's CPU, counted from its cgroup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct CpuApp {
    /// Named as memory by app names it.
    pub name: String,
    /// What kind of group it is: "app", "service", "scope", "Switchyard",
    /// "process" (grouped by name in a shared scope).
    pub detail: String,
    /// Cores busy since the last sample: 2.0 is two threads flat out.
    pub cores: f32,
    /// Cores busy, smoothed over a few seconds. The list is ordered by it,
    /// so it does not reshuffle every second.
    pub recent: f32,
    /// It runs at idle weight or nice, so it only gets cycles nobody else
    /// wants.
    pub yields: bool,
    /// The cores its cgroup may use (`cpu.max`), when capped.
    pub cap: Option<f32>,
    /// The cap held it back since the last sample.
    pub capped: bool,
    /// Percent of the last 10 s its tasks waited for a CPU, when that is
    /// worth saying.
    pub waiting: Option<f32>,
    pub procs: usize,
    /// Its busiest commands, while it is busy and they say more than its
    /// name (a terminal running `rustc`).
    #[serde(default)]
    pub commands: Vec<Command>,
    /// Its cgroup went away in the last ten seconds: a shadow, kept so the
    /// list does not jump.
    #[serde(default)]
    pub gone: bool,
}

/// A command inside an app, and how many of its processes were busy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Command {
    pub name: String,
    pub procs: usize,
}

impl CpuApp {
    /// What the app is doing, for the line under its name: its commands or
    /// kind, then whatever is holding it back. "app · rustc ×14, cargo ·
    /// waiting 18%".
    pub fn describe(&self) -> String {
        if self.gone {
            return "ended".into();
        }
        let mut parts = vec![if self.commands.is_empty() {
            self.detail.clone()
        } else {
            self.commands
                .iter()
                .map(|c| {
                    if c.procs > 1 {
                        format!("{} ×{}", c.name, c.procs)
                    } else {
                        c.name.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        }];
        if self.yields {
            parts.push("yields".into());
        }
        if let (true, Some(cap)) = (self.capped, self.cap) {
            parts.push(format!("capped at {}", cores_text(cap)));
        }
        if let Some(w) = self.waiting {
            parts.push(format!("waiting {w:.0}%"));
        }
        parts.retain(|p| !p.is_empty());
        parts.join(" · ")
    }
}

/// Cores, as few digits as say it: "11.7", "0.88", "0.04".
pub fn cores_text(cores: f32) -> String {
    if cores >= 1.0 {
        format!("{cores:.1}")
    } else {
        format!("{cores:.2}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Memory {
    pub total: u64,
    pub available: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    /// Recent used percentage, oldest first.
    pub history: Vec<f32>,
}

impl Memory {
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.available)
    }

    pub fn used_pct(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            self.used() as f32 / self.total as f32 * 100.0
        }
    }
}

/// Pressure stall information: the share of time something waited on a
/// resource. `some` means at least one task waited; `full` means all did.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
pub struct Psi {
    pub some10: f32,
    pub some60: f32,
    pub some300: f32,
    pub full10: f32,
    pub full60: f32,
    pub full300: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Pressure {
    pub cpu: Option<Psi>,
    pub memory: Option<Psi>,
    pub io: Option<Psi>,
    /// The worst `some10` of the three on each recent sample, oldest
    /// first.
    #[serde(default)]
    pub history: Vec<f32>,
}

impl Pressure {
    /// What work waits on most right now, by `some10`: ("cpu", 3.8).
    pub fn worst(&self) -> Option<(&'static str, f32)> {
        [
            ("cpu", self.cpu),
            ("memory", self.memory),
            ("disk", self.io),
        ]
        .into_iter()
        .filter_map(|(n, p)| p.map(|p| (n, p.some10)))
        .fold(None, |best: Option<(&str, f32)>, (n, v)| match best {
            Some((_, b)) if b >= v => best,
            _ => Some((n, v)),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Gpu {
    /// Stable device identifier (PCI bus ID when known).
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub usage: Option<f32>,
    pub temp: Option<f32>,
    /// The temperature where the card slows itself down, as it reports it.
    #[serde(default)]
    pub temp_limit: Option<f32>,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
    pub power_w: Option<f32>,
    /// The card says it is slowing down for heat right now (NVML).
    #[serde(default)]
    pub throttling: bool,
    /// Fan speed in percent of its maximum (NVML).
    #[serde(default)]
    pub fan: Option<f32>,
    pub history: Vec<f32>,
    /// Recent temperatures, oldest first.
    #[serde(default)]
    pub temp_history: Vec<f32>,
}

impl Gpu {
    /// Stable key suffix for lamp rules, distinguishing twin cards by PCI ID.
    pub fn key_id(&self) -> &str {
        if self.id.is_empty() {
            &self.name
        } else {
            &self.id
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiskKind {
    #[default]
    Local,
    Network,
    /// An automount point with nothing mounted on it right now.
    OnDemand,
}

// A kind from a newer daemon reads as a local disk.
impl_str_deserialize!(
    DiskKind,
    "a disk kind",
    "network" => DiskKind::Network,
    "ondemand" => DiskKind::OnDemand,
    _ => DiskKind::Local
);

/// One physical disk (or network share) and the filesystems on it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Disk {
    /// Kernel name (`nvme0n1`) or share source (`//192.168.1.51/private`).
    pub name: String,
    pub model: Option<String>,
    pub kind: DiskKind,
    pub temp: Option<f32>,
    /// The drive's own warning temperature (NVMe WCTEMP), as it reports it.
    #[serde(default)]
    pub temp_limit: Option<f32>,
    pub filesystems: Vec<Filesystem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Filesystem {
    pub source: String,
    pub fstype: String,
    /// Mount points, the main one first.
    pub mounts: Vec<String>,
    pub total: u64,
    pub used: u64,
    pub avail: u64,
    /// How many files it can hold and how many more fit; 0 where there is no
    /// fixed number (btrfs, vfat).
    #[serde(default)]
    pub inodes: u64,
    #[serde(default)]
    pub inodes_free: u64,
    pub readonly: bool,
    /// The kernel stopped writing to it (it was writable before, or says it
    /// is in emergency read-only mode): what an error does to a filesystem.
    #[serde(default)]
    pub turned_readonly: bool,
    /// The last size query did not answer in time, or failed (a share that
    /// went away).
    #[serde(default)]
    pub stale: bool,
    /// What the size query failed with, when it answered with an error.
    #[serde(default)]
    pub error: Option<String>,
    /// How long the last answered size query took, for network shares.
    #[serde(default)]
    pub probe_ms: Option<f32>,
    /// The server behind a network share.
    #[serde(default)]
    pub server: Option<String>,
    /// While the share is stale: whether its server still answers ping.
    #[serde(default)]
    pub server_up: Option<bool>,
}

impl Filesystem {
    /// What a stale share's state says: whether it is the share or the
    /// server that went away.
    pub fn stale_text(&self) -> String {
        if let Some(e) = &self.error {
            return format!("not answering ({e})");
        }
        let server = self.server.as_deref().unwrap_or("the server");
        match self.server_up {
            Some(true) => format!("not answering, but {server} is up"),
            Some(false) => format!("not answering: {server} is unreachable"),
            None => "not answering".into(),
        }
    }

    /// Percent of its inodes in use, where it has a fixed number.
    pub fn inodes_pct(&self) -> Option<f32> {
        (self.inodes > 0)
            .then_some((1.0 - self.inodes_free as f64 / self.inodes as f64) as f32 * 100.0)
    }

    /// A share whose size query answered, but slowly.
    pub fn slow(&self) -> bool {
        self.probe_ms.is_some_and(|ms| ms > 300.0)
    }

    pub fn used_pct(&self) -> f32 {
        let denom = self.used + self.avail;
        if denom == 0 {
            0.0
        } else {
            self.used as f32 / denom as f32 * 100.0
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AppUsage {
    pub name: String,
    /// "38 procs", "scope", "service".
    pub detail: String,
    pub mem: u64,
    /// The memory limit of the app's cgroup, when it has one (lowprio).
    pub cap: Option<u64>,
    pub procs: usize,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    #[default]
    Calm,
    HeadsUp,
    Act,
}

// A word from a newer daemon reads as heads-up: something is said, and not
// knowing the word is no reason to call it calm.
impl_str_deserialize!(
    Level,
    "a lamp level",
    "calm" => Level::Calm,
    "act" => Level::Act,
    _ => Level::HeadsUp
);

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Calm => "calm",
            Level::HeadsUp => "heads-up",
            Level::Act => "act",
        }
    }
}

/// Where one temperature sensor turns the lamp yellow and red, in °C.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempLimit {
    pub warn: f32,
    pub act: f32,
}

impl TempLimit {
    /// "58 / 95°C": the reading next to the point where the part throttles.
    pub fn show(&self, temp: f32) -> String {
        format!("{temp:.0} / {:.0}°C", self.act)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Reason {
    pub level: Level,
    /// Severity rank within `level` so an ack ends if the same reason gets worse.
    pub rank: u64,
    pub text: String,
    /// The drawer tab that explains it.
    pub tab: String,
    /// Which rule raised it (`cpu.temp`, `fs:/data`), stable across samples.
    pub key: String,
}

/// The bar lamp: the most urgent level and every reason behind it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Lamp {
    pub level: Level,
    pub reasons: Vec<Reason>,
    /// Reasons acknowledged with `rh ack`: still true, not lighting the lamp.
    pub acked: Vec<Reason>,
    /// What this machine gives no reading of, so no rule watches it: "CPU
    /// temperature", "memory pressure".
    pub unwatched: Vec<String>,
    /// Nothing at all could be read: calm would be a guess.
    pub blind: bool,
}

impl Lamp {
    /// What the lamp says about one rule, acknowledged or not, so a reading
    /// is amber or red only when the lamp agrees.
    pub fn level_of(&self, key: &str) -> Level {
        self.reasons
            .iter()
            .chain(&self.acked)
            .filter(|r| r.key == key)
            .map(|r| r.level)
            .max()
            .unwrap_or_default()
    }
}

/// Another machine's lamp, read from its daemon.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RemoteHost {
    /// The name in the config.
    pub name: String,
    pub addr: String,
    /// It answers: one missed ask is not a failure, two in a row are.
    pub online: bool,
    /// Asks missed in a row.
    #[serde(default)]
    pub misses: u32,
    /// It may be off or asleep (`sleeps`), so not answering lights nothing.
    #[serde(default)]
    pub sleeps: bool,
    /// It has answered at least once since the daemon started.
    pub ever: bool,
    /// The host rejected our token.
    #[serde(default)]
    pub auth_failed: bool,
    /// The host has never answered past the startup grace period.
    #[serde(default)]
    pub overdue: bool,
    /// Switchyard, which carries this host's lamp, is not answering, so
    /// nothing is known about the host itself.
    #[serde(default)]
    pub unseen: bool,
    /// The host reports that none of its own sensors can be read.
    #[serde(default)]
    pub blind: bool,
    /// The host's lamp timestamp is stale or frozen.
    #[serde(default)]
    pub stale: bool,
    /// Its own host name.
    pub hostname: String,
    pub level: Level,
    /// Its reasons, most urgent first, as it words them.
    pub reasons: Vec<Reason>,
    /// It is in a recording session.
    pub session: bool,
    /// Where this entry came from: "" or "tcp" for `remote.hosts`,
    /// "switchyard" for peers watched through `yard.sock`.
    #[serde(default)]
    pub source: String,
    /// Whether live stats can be requested for this host on demand.
    #[serde(default)]
    pub inspectable: bool,
    /// State reported by the source (for example "up", "down", "starting").
    #[serde(default)]
    pub state: String,
    /// Extra detail reported by the source.
    #[serde(default)]
    pub detail: String,
}

/// A listening TCP port or bound UDP service port.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Port {
    /// `tcp` or `udp`.
    pub proto: String,
    pub port: u16,
    /// The address it is bound to.
    pub addr: String,
    /// `all` (every interface), `address` (one interface) or `loopback`
    /// (this machine only).
    pub exposure: String,
    pub uid: u32,
    /// The process holding it, when it is ours to look at.
    pub pid: Option<u32>,
    pub process: Option<String>,
    /// The directory the process runs in: which repo started it.
    pub cwd: Option<String>,
}

/// One app's connections off this machine: its TCP traffic and who it talks
/// to. Loopback connections are left out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct NetApp {
    /// The app, named as memory by app names it; `system` or `uid N` for a
    /// process that is not ours to look at.
    pub name: String,
    /// Bytes per second over its TCP connections. UDP (QUIC) carries no
    /// byte counts, so it is not in here.
    pub down: f64,
    pub up: f64,
    /// Open TCP connections and connected UDP sockets.
    pub tcp: usize,
    pub udp: usize,
    /// Who it talks to, busiest first, at most eight.
    pub peers: Vec<Peer>,
    /// How many peers it talks to, counting those left out of `peers`.
    #[serde(default)]
    pub peer_count: usize,
    /// Bytes per second both ways, smoothed over a few seconds. The list is
    /// ordered by it, so it does not reshuffle every second.
    #[serde(default)]
    pub recent: f64,
    /// Its connections have all closed in the last ten seconds: a shadow,
    /// kept so the list does not jump as short connections come and go.
    #[serde(default)]
    pub gone: bool,
}

impl NetApp {
    /// "12 TCP · 3 UDP".
    pub fn counts(&self) -> String {
        match (self.tcp, self.udp) {
            (t, 0) => format!("{t} TCP"),
            (0, u) => format!("{u} UDP"),
            (t, u) => format!("{t} TCP · {u} UDP"),
        }
    }

    /// The first `n` peers, then how many more: "192.0.2.1:443, [2001:db8::1]:443 +4".
    pub fn peers_text(&self, n: usize) -> String {
        let mut s = self
            .peers
            .iter()
            .take(n)
            .map(Peer::endpoint)
            .collect::<Vec<_>>()
            .join(", ");
        let more = self.peer_count.max(self.peers.len()).saturating_sub(n);
        if more > 0 {
            s.push_str(&format!(" +{more}"));
        }
        s
    }
}

/// One remote address and port an app talks to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Peer {
    /// `tcp` or `udp`.
    pub proto: String,
    pub addr: String,
    pub port: u16,
    /// Connections to it.
    pub conns: usize,
    /// Bytes per second (TCP only).
    pub down: f64,
    pub up: f64,
}

impl Peer {
    /// `192.0.2.1:443`, `[2001:db8::1]:443`, with `/udp` for UDP.
    pub fn endpoint(&self) -> String {
        let udp = if self.proto == "udp" { "/udp" } else { "" };
        if self.addr.contains(':') {
            format!("[{}]:{}{udp}", self.addr, self.port)
        } else {
            format!("{}:{}{udp}", self.addr, self.port)
        }
    }
}

/// One stage/unit timing span from `lamproom-session`'s boot timeline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct BootSpan {
    pub stage: u8,
    pub name: String,
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Summary of the current session's startup written by `lamproom-session`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct BootTimeline {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub compositor: String,
    #[serde(default)]
    pub total_ms: u64,
    #[serde(default)]
    pub spans: Vec<BootSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Fan {
    pub name: String,
    pub rpm: u32,
}

/// What the sound cards are doing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Audio {
    /// Running PCM streams.
    pub streams: Vec<AudioStream>,
    /// Hardware MIDI devices that are plugged in.
    pub midi: Vec<String>,
    /// PipeWire's graph, while the drawer is open or a session is on.
    #[serde(default)]
    pub graph: Option<AudioGraph>,
}

impl Audio {
    /// Something is recording from a sound card.
    pub fn capturing(&self) -> bool {
        self.streams.iter().any(|s| s.capture)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AudioStream {
    /// The card's name ("Yeti X").
    pub card: String,
    /// `card4/pcm0c`.
    pub device: String,
    /// Recording rather than playing.
    pub capture: bool,
    pub rate: Option<u32>,
    pub format: String,
    pub channels: Option<u32>,
    /// The process holding the device (`pipewire`, or an app using ALSA
    /// directly).
    pub owner: Option<String>,
    /// One period, when an app holds the device itself. Behind a sound
    /// server the server's quantum is what counts.
    pub latency_ms: Option<f32>,
}

/// PipeWire's graph, from its profiler.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AudioGraph {
    /// The driver node the graph runs on.
    pub driver: String,
    /// Samples per cycle.
    pub quantum: i64,
    pub rate: u32,
    /// Percent of each cycle spent processing.
    pub load: f32,
    /// Xruns (dropouts) in the last minute.
    pub xruns_minute: u32,
}

impl AudioGraph {
    /// One cycle, in milliseconds.
    pub fn latency_ms(&self) -> f32 {
        if self.rate == 0 {
            0.0
        } else {
            self.quantum as f32 / self.rate as f32 * 1000.0
        }
    }
}

/// A recording session: while it is on, audio dropouts and loud fans light
/// the lamp, and the session itself does not turn it red.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
pub struct Session {
    /// Unix seconds when it started.
    pub since: f64,
    /// Started on its own because an app is recording (`session.auto`),
    /// rather than with `rh session on`.
    #[serde(default)]
    pub auto: bool,
}

/// An hour or a day of the vital signs, from the daemon's trend
/// (`crate::trend`): for `{"cmd":"trend"}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Trend {
    /// How far back it reaches from `end`, in seconds.
    pub span: f64,
    /// Seconds between points.
    pub step: f64,
    /// When it was read, in Unix seconds.
    pub end: f64,
    pub series: Vec<TrendSeries>,
}

impl Trend {
    pub fn get(&self, name: &str) -> Option<&TrendSeries> {
        self.series.iter().find(|s| s.name == name)
    }
}

/// One vital sign over the trend's span: "cpu", "cpu.temp", "gpu",
/// "memory", "waiting" (the worst pressure stall) or "network" (the busier
/// direction, in bytes a second).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TrendSeries {
    pub name: String,
    pub points: Vec<TrendPoint>,
}

/// One step of a series: when it starts, and its lowest, highest and mean
/// reading.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct TrendPoint {
    pub t: f64,
    pub lo: f32,
    pub hi: f32,
    pub mean: f32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_round_trip_and_new_ones_have_a_fallback() {
        for l in [Level::Calm, Level::HeadsUp, Level::Act] {
            let w = serde_json::to_string(&l).unwrap();
            assert_eq!(w, format!("\"{}\"", l.as_str()));
            assert_eq!(serde_json::from_str::<Level>(&w).unwrap(), l);
        }
        assert_eq!(
            serde_json::from_str::<Level>("\"muted\"").unwrap(),
            Level::HeadsUp
        );
        for k in [DiskKind::Local, DiskKind::Network, DiskKind::OnDemand] {
            let w = serde_json::to_string(&k).unwrap();
            assert_eq!(serde_json::from_str::<DiskKind>(&w).unwrap(), k);
        }
        assert_eq!(
            serde_json::from_str::<DiskKind>("\"tape\"").unwrap(),
            DiskKind::Local
        );
    }
}
