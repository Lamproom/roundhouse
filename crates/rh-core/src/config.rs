//! `~/.config/roundhouse/config.toml`. Every key is optional; an empty or
//! missing file gives a working drawer, and a key that is wrong costs only
//! itself.

use crate::model::TempLimit;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub bar: BarConfig,
    pub theme: ThemeConfig,
    pub drawer: DrawerConfig,
    pub storage: StorageConfig,
    pub lamp: LampConfig,
    pub network: NetworkConfig,
    pub session: SessionConfig,
    pub remote: RemoteConfig,
    pub updates: UpdatesConfig,
    pub health: HealthConfig,
}

/// What counts as damage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HealthConfig {
    /// Programs whose crashes light nothing, by path; `*` stands for
    /// anything, slashes included. Setting it replaces the defaults, which
    /// leave out scratch space and Cargo's builds.
    pub ignore_coredumps: Vec<String>,
    /// Cgroups whose crashes light nothing, matched as globs against
    /// `COREDUMP_CGROUP` (`*` stands for anything, slashes included).
    pub ignore_coredump_cgroups: Vec<String>,
    /// Let `rh smart check` and `rh updates check` read drives through
    /// `sudo -n smartctl` when they may not on their own. It never asks for a
    /// password.
    pub smart_sudo: bool,
}

impl Default for HealthConfig {
    fn default() -> Self {
        HealthConfig {
            ignore_coredumps: ["/tmp/*", "/var/tmp/*", "/scratch/*", "*/target/*"]
                .map(String::from)
                .to_vec(),
            ignore_coredump_cgroups: vec![],
            smart_sudo: false,
        }
    }
}

/// How the Updates tab's buttons update this machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct UpdatesConfig {
    /// What updates this machine, run by `sh -c` in a terminal.
    pub command: String,
    /// The terminal to run it in. Empty: `$TERMINAL`, else the first of
    /// kitty, foot, alacritty, ghostty, wezterm, konsole, gnome-terminal
    /// and xterm that is installed.
    pub terminal: String,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        UpdatesConfig {
            command: "topgrade".into(),
            terminal: String::new(),
        }
    }
}

/// Lamps across machines.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteConfig {
    /// Serve this machine's lamp on one address (`100.101.102.103` or
    /// `host:port`, port 7461 by default), such as its tailnet IP. Never
    /// every interface. Read once, at daemon start.
    pub listen: Option<String>,
    /// Readers must send this. Nothing is served without one.
    pub token: String,
    /// Other machines to watch.
    pub hosts: Vec<RemoteHostConfig>,
    /// Watch linked Switchyard peers from the local `yard.sock`.
    pub switchyard: bool,
    /// Override the local Switchyard socket path (`yard.sock`).
    pub switchyard_socket: Option<String>,
    /// Switchyard peers that are often off or asleep, by name: not answering
    /// lights nothing.
    pub switchyard_sleeps: Vec<String>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            listen: None,
            token: String::new(),
            hosts: vec![],
            switchyard: true,
            switchyard_socket: None,
            switchyard_sleeps: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteHostConfig {
    pub name: String,
    /// `host` or `host:port`.
    pub addr: String,
    pub token: String,
    /// A machine that is often off or asleep: not answering lights nothing.
    pub sleeps: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct BarConfig {
    /// The glyph the bar module shows.
    pub icon: String,
    /// Glyphs for the other states, so the lamp reads without color (for
    /// color-blind eyes or a one-color bar).
    pub icon_heads_up: Option<String>,
    pub icon_act: Option<String>,
    pub icon_offline: Option<String>,
    /// Shown while a recording session is on; unset, `icon`.
    pub icon_session: Option<String>,
    /// The number beside the icon: `cpu.temp`, `cpu`, `memory`, `gpu.temp`,
    /// `gpu` or `none`.
    pub pin: String,
    /// The layer-shell namespace of the bar surface, used to find its edge.
    pub namespace: String,
}

impl Default for BarConfig {
    fn default() -> Self {
        BarConfig {
            icon: "\u{f0765}".into(),
            icon_heads_up: Some("\u{f0028}".into()),
            icon_act: Some("\u{f0029}".into()),
            icon_offline: Some("\u{f0766}".into()),
            icon_session: None,
            pin: "none".into(),
            namespace: "waybar".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    /// Ignored. The drawer used to take its colors and font from waybar's
    /// style.css; now every drawer shares one palette. Still read, so
    /// a config that sets it is not an error.
    pub from: String,
    /// Ignored, like `from`. `@define-color ba_accent` in a style.css
    /// recolors the accent.
    pub accent: Option<String>,
    /// The drawer's font family.
    pub font: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DrawerConfig {
    /// Panel width in logical pixels.
    pub width: f64,
    /// Largest height as a fraction of the monitor.
    pub max_height: f64,
    /// Gap between the bar and the panel.
    pub gap: f64,
    /// Tabs in order. Unknown names are ignored.
    pub tabs: Vec<String>,
}

impl Default for DrawerConfig {
    fn default() -> Self {
        DrawerConfig {
            width: 460.0,
            max_height: 0.8,
            gap: 8.0,
            tabs: vec![
                "machine".into(),
                "storage".into(),
                "network".into(),
                "ports".into(),
                "updates".into(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    /// Mount points to leave out. A filesystem disappears only when all of
    /// its mount points are hidden.
    pub hide: Vec<String>,
    /// More cache directories to size beside the trash and pacman's cache.
    /// One that does not exist is left out.
    pub caches: Vec<String>,
    /// Directories watched for multi-day size growth by `rh storage scan`.
    pub watch_growth: Vec<String>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        StorageConfig {
            hide: vec![],
            caches: vec!["~/.cache/paru".into(), "~/.cache/yay".into()],
            watch_growth: vec![
                "~/.t3".into(),
                "~/.claude".into(),
                "/scratch".into(),
                "~/.cache".into(),
                "~/.local/state".into(),
                "/var/cache/pacman/pkg".into(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct LampConfig {
    /// Filesystem use, in percent.
    pub disk_warn: f32,
    pub disk_act: f32,
    /// A filesystem with this much free (GiB) is not a heads-up however full
    /// it is in percent: 15% of a big disk is plenty. Act ignores it.
    pub disk_ample_gb: f32,
    /// CPU package temperature, in °C. Unset, each one follows the part's
    /// own limit (see `TempLimit`).
    pub cpu_temp_warn: Option<f32>,
    pub cpu_temp_act: Option<f32>,
    /// GPU temperature, in °C.
    pub gpu_temp_warn: Option<f32>,
    pub gpu_temp_act: Option<f32>,
    /// NVMe and disk temperature, in °C.
    pub drive_temp_warn: Option<f32>,
    pub drive_temp_act: Option<f32>,
    /// Memory pressure (PSI `some` avg60), in percent of time stalled.
    pub mem_pressure_warn: f32,
    /// Memory pressure (PSI `full` avg10).
    pub mem_pressure_act: f32,
    /// Available memory under this percentage of total is a problem.
    pub mem_free_act: f32,
    /// During a recording session, a fan at or above this speed (RPM) is a
    /// heads-up: it is in the take.
    pub fan_loud_rpm: u32,
    /// The same for a GPU fan, in percent.
    pub fan_loud_pct: f32,
    /// Failed systemd units, system and user, are a heads-up.
    pub units: bool,
    /// Running a kernel or an NVIDIA driver an upgrade replaced is a
    /// heads-up.
    pub reboot: bool,
    /// Seconds a temperature must stay past its heads-up line before the
    /// lamp rises, so a spike does not change the light.
    pub attack: f32,
    /// Seconds a part must sit at its limit before the lamp says act. Modern
    /// CPUs boost until they reach their limit, so touching it is normal.
    pub sustain: f32,
    /// Seconds a condition must stay clear before the lamp falls.
    pub release: f32,
}

impl Default for LampConfig {
    fn default() -> Self {
        LampConfig {
            disk_warn: 85.0,
            disk_act: 95.0,
            disk_ample_gb: 200.0,
            cpu_temp_warn: None,
            cpu_temp_act: None,
            gpu_temp_warn: None,
            gpu_temp_act: None,
            drive_temp_warn: None,
            drive_temp_act: None,
            mem_pressure_warn: 10.0,
            mem_pressure_act: 10.0,
            mem_free_act: 5.0,
            fan_loud_rpm: 1600,
            fan_loud_pct: 60.0,
            units: true,
            reboot: true,
            attack: 10.0,
            sustain: 30.0,
            release: 30.0,
        }
    }
}

/// Degrees under a part's own limit where the lamp turns yellow.
pub const TEMP_HEADROOM: f32 = 10.0;

/// Builds the thresholds for one sensor: the keys the user set, else
/// `TEMP_HEADROOM` under the hardware's limit and the limit itself, else
/// `fallback` when the hardware reports nothing.
fn temp_limit(
    warn: Option<f32>,
    act: Option<f32>,
    hw: Option<f32>,
    fallback: TempLimit,
) -> TempLimit {
    let base = hw.map_or(fallback, |l| TempLimit {
        warn: l - TEMP_HEADROOM,
        act: l,
    });
    let act = act.unwrap_or(base.act);
    TempLimit {
        warn: warn.unwrap_or(base.warn).min(act),
        act,
    }
}

impl LampConfig {
    /// `hw` is the CPU's TjMax when known.
    pub fn cpu_temp(&self, hw: Option<f32>) -> TempLimit {
        let fallback = TempLimit {
            warn: 85.0,
            act: 95.0,
        };
        temp_limit(self.cpu_temp_warn, self.cpu_temp_act, hw, fallback)
    }

    /// `hw` is the card's slowdown temperature when known.
    pub fn gpu_temp(&self, hw: Option<f32>) -> TempLimit {
        let fallback = TempLimit {
            warn: 83.0,
            act: 90.0,
        };
        temp_limit(self.gpu_temp_warn, self.gpu_temp_act, hw, fallback)
    }

    /// `hw` is the drive's warning temperature when known.
    pub fn drive_temp(&self, hw: Option<f32>) -> TempLimit {
        let fallback = TempLimit {
            warn: 65.0,
            act: 75.0,
        };
        temp_limit(self.drive_temp_warn, self.drive_temp_act, hw, fallback)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
    /// Show the public IP (and IPv6, and how the NAT maps ports). Off by
    /// default because it asks third parties
    /// (the `stun` servers) once a minute while the drawer is open.
    pub public_ip: bool,
    /// STUN servers to ask (`host:port`). Two let the drawer say how the NAT
    /// maps ports.
    pub stun: Vec<String>,
    /// `bytes` (kB/s, the default) or `bits` (Mb/s, like link speeds).
    pub units: String,
    /// Also check past the router: an ICMP echo to `probe_host` and a DNS
    /// lookup of `probe_name`, every 10 s while the drawer is open and every
    /// 30 s otherwise. Off by default: it talks to the internet.
    pub internet_check: bool,
    pub probe_host: String,
    pub probe_name: String,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        NetworkConfig {
            public_ip: false,
            stun: vec![
                "stun.cloudflare.com:3478".into(),
                "stun.l.google.com:19302".into(),
            ],
            units: "bytes".into(),
            internet_check: false,
            probe_host: "1.1.1.1".into(),
            probe_name: "example.com".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    /// Start a recording session on its own while an app records from a
    /// sound card, and end it 30 s after the recording stops.
    pub auto: bool,
    /// Only these cards start one (names as in `rh status`, such as
    /// "Yeti X"). Empty means any card, a webcam's microphone included.
    pub cards: Vec<String>,
}

/// The drawer's tabs.
pub const TABS: [&str; 5] = ["machine", "storage", "network", "ports", "updates"];
const PINS: [&str; 6] = ["none", "cpu", "cpu.temp", "memory", "gpu", "gpu.temp"];
const UNITS: [&str; 2] = ["bytes", "bits"];

/// What reading the config file found wrong, one line per problem.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Problems(pub Vec<String>);

impl Problems {
    /// Every problem, or `None` when the file is fine.
    pub fn text(&self) -> Option<String> {
        (!self.0.is_empty()).then(|| self.0.join("\n"))
    }
}

/// Formats a TOML parse error using only its line, column and message (never
/// echoing the raw source line, which can contain `remote.token`).
fn format_toml_error(text: &str, err: &toml::de::Error) -> String {
    let Some(span) = err.span() else {
        return format!("TOML parse error: {}", crate::printable(err.message()));
    };
    let mut safe = span.start.min(text.len());
    while safe > 0 && !text.is_char_boundary(safe) {
        safe -= 1;
    }
    let prefix = &text[..safe];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
    let col = text[line_start..safe].chars().count() + 1;
    let line_end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |i| line_start + i);
    let source_line = &text[line_start..line_end];
    if source_line.to_ascii_lowercase().contains("token") {
        return format!(
            "TOML parse error at line {line}, column {col}: invalid value for token (must be a quoted string)"
        );
    }
    format!(
        "TOML parse error at line {line}, column {col}: {}",
        crate::printable(err.message())
    )
}

fn insert_at(table: &mut toml::Table, section: Option<&str>, key: &str, value: toml::Value) {
    match section {
        Some(s) => {
            let t = table
                .entry(s)
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let Some(t) = t.as_table_mut() {
                t.insert(key.into(), value);
            }
        }
        None => {
            table.insert(key.into(), value);
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        toml::from_str(text).map_err(|e| format_toml_error(text, &e))
    }

    /// Reads a config key by key, so a typo costs the key it is in and not
    /// the whole file. `None` when the text is not TOML at all.
    pub fn read(text: &str) -> (Option<Config>, Problems) {
        let mut problems = vec![];
        let mut cfg = match Config::parse(text) {
            Ok(c) => c,
            Err(_) => {
                let whole: toml::Table = match text.parse() {
                    Ok(t) => t,
                    Err(e) => return (None, Problems(vec![format_toml_error(text, &e)])),
                };
                let mut good = toml::Table::new();
                let mut cfg = Config::default();
                let mut keep = |section: Option<&str>, key: &str, value: &toml::Value| {
                    let mut next = good.clone();
                    insert_at(&mut next, section, key, value.clone());
                    let name = match section {
                        Some(s) => format!("{s}.{key}"),
                        None => key.to_string(),
                    };
                    let is_secret = key == "token" || name.ends_with(".token");
                    match next.clone().try_into::<Config>() {
                        Ok(c) => {
                            good = next;
                            cfg = c;
                        }
                        Err(e) => {
                            if !is_secret {
                                if let Some(items) = value
                                    .as_array()
                                    .filter(|a| a.iter().any(|it| it.is_table()))
                                {
                                    let mut kept = Vec::new();
                                    for (idx, item) in items.iter().enumerate() {
                                        let Some(tbl) = item.as_table() else {
                                            problems
                                                .push(format!("{name}[{idx}]: expected a table"));
                                            continue;
                                        };
                                        let mut one = good.clone();
                                        insert_at(
                                            &mut one,
                                            section,
                                            key,
                                            toml::Value::Array(vec![item.clone()]),
                                        );
                                        if one.try_into::<Config>().is_ok() {
                                            kept.push(item.clone());
                                            continue;
                                        }
                                        let mut elem = toml::Table::new();
                                        for (fk, fv) in tbl {
                                            let mut cand = elem.clone();
                                            cand.insert(fk.clone(), fv.clone());
                                            let mut probe = good.clone();
                                            insert_at(
                                                &mut probe,
                                                section,
                                                key,
                                                toml::Value::Array(vec![toml::Value::Table(
                                                    cand.clone(),
                                                )]),
                                            );
                                            match probe.try_into::<Config>() {
                                                Ok(_) => elem = cand,
                                                Err(fe) => {
                                                    if fk == "token" {
                                                        problems.push(format!(
                                                            "{name}[{idx}].{fk}: must be a quoted string"
                                                        ));
                                                    } else {
                                                        problems.push(format!(
                                                            "{name}[{idx}].{fk}: {}",
                                                            crate::printable(fe.message())
                                                        ));
                                                    }
                                                }
                                            }
                                        }
                                        let mut check = good.clone();
                                        insert_at(
                                            &mut check,
                                            section,
                                            key,
                                            toml::Value::Array(vec![toml::Value::Table(
                                                elem.clone(),
                                            )]),
                                        );
                                        if check.try_into::<Config>().is_ok() {
                                            kept.push(toml::Value::Table(elem));
                                        }
                                    }
                                    if !kept.is_empty() {
                                        let mut next_arr = good.clone();
                                        insert_at(
                                            &mut next_arr,
                                            section,
                                            key,
                                            toml::Value::Array(kept),
                                        );
                                        if let Ok(c) = next_arr.clone().try_into::<Config>() {
                                            good = next_arr;
                                            cfg = c;
                                        }
                                    }
                                    return;
                                }
                            }
                            if is_secret {
                                problems.push(format!("{name}: must be a quoted string"));
                            } else {
                                problems.push(format!("{name}: {}", crate::printable(e.message())));
                            }
                        }
                    }
                };
                for (section, v) in &whole {
                    match v.as_table() {
                        // An unknown section is one problem, not one per key.
                        Some(t) if Config::parse(&format!("[{section:?}]")).is_ok() => {
                            for (k, v) in t {
                                keep(Some(section), k, v);
                            }
                        }
                        _ => keep(None, section, v),
                    }
                }
                cfg
            }
        };
        problems.extend(cfg.check());
        (Some(cfg), Problems(problems))
    }

    /// Values that parse but mean nothing, leaving out bad values so every
    /// field matches what the config claims.
    fn check(&mut self) -> Vec<String> {
        let mut out = vec![];
        let mut one_of = |key: &str, value: &mut String, default: &str, of: &[&str]| {
            if !of.contains(&value.as_str()) {
                out.push(format!(
                    "{key}: `{}` is not one of {}",
                    crate::printable(value),
                    of.join(", ")
                ));
                *value = default.to_string();
            }
        };
        one_of("bar.pin", &mut self.bar.pin, "none", &PINS);
        one_of("network.units", &mut self.network.units, "bytes", &UNITS);
        if !self.drawer.tabs.is_empty() {
            self.drawer.tabs.retain(|t| {
                if TABS.contains(&t.as_str()) {
                    true
                } else {
                    out.push(format!(
                        "drawer.tabs: `{}` is not one of {}",
                        crate::printable(t),
                        TABS.join(", ")
                    ));
                    false
                }
            });
            if self.drawer.tabs.is_empty() {
                self.drawer.tabs = DrawerConfig::default().tabs;
            }
        }
        if self.lamp.disk_warn > self.lamp.disk_act {
            out.push(format!(
                "lamp.disk_warn: {} is past disk_act ({}), so it never shows",
                self.lamp.disk_warn, self.lamp.disk_act
            ));
        }
        if let Some(l) = &self.remote.listen {
            if let Err(e) = crate::remote::listen_addr(l) {
                out.push(e);
            }
        }
        if !self.remote.hosts.is_empty() {
            let mut seen_hosts = HashSet::with_capacity(self.remote.hosts.len());
            let mut kept_hosts = Vec::with_capacity(self.remote.hosts.len());
            for h in std::mem::take(&mut self.remote.hosts) {
                if h.name.trim().is_empty() {
                    out.push("remote.hosts: a host has an empty name (left out)".into());
                    continue;
                }
                if h.addr.trim().is_empty() {
                    out.push(format!(
                        "remote.hosts.{}: addr is empty (left out)",
                        crate::printable(&h.name)
                    ));
                    continue;
                }
                if !seen_hosts.insert(h.name.clone()) {
                    out.push(format!(
                        "remote.hosts.{}: duplicate host name (left out)",
                        crate::printable(&h.name)
                    ));
                    continue;
                }
                kept_hosts.push(h);
            }
            self.remote.hosts = kept_hosts;
        }
        out
    }

    /// Loads the config file. What is wrong with it comes back too, so the
    /// bar and the drawer can say so.
    pub fn load() -> (Config, Option<String>) {
        Config::load_over(&Config::default())
    }

    /// Like [`Config::load`], but a file that is not TOML or cannot be read
    /// keeps `prev` rather than falling back to the defaults.
    pub fn load_over(prev: &Config) -> (Config, Option<String>) {
        Config::load_over_path(&crate::paths::config_file(), prev)
    }

    pub fn load_over_path(path: &Path, prev: &Config) -> (Config, Option<String>) {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (Config::default(), None);
            }
            Err(e) => {
                return (
                    prev.clone(),
                    Some(format!(
                        "cannot read config: {}",
                        crate::printable(&e.to_string())
                    )),
                );
            }
        };
        let (cfg, problems) = Config::read(&text);
        (cfg.unwrap_or_else(|| prev.clone()), problems.text())
    }
}

/// The first config problem on one short line, for the bar's tooltip:
/// "lamp.disk_wran: unknown field `disk_wran` (and 2 more)".
pub fn first_problem(text: &str) -> String {
    let mut lines = text.lines();
    let first = crate::printable(lines.next().unwrap_or_default());
    let first = first.split(", expected").next().unwrap_or(&first);
    // A syntax error is one problem drawn over several lines.
    let more = if first.starts_with("TOML") {
        0
    } else {
        lines.count()
    };
    match more {
        0 => first.to_string(),
        n => format!("{first} (and {n} more)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_default() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn partial_tables() {
        let c =
            Config::parse("[bar]\npin = \"gpu.temp\"\n[storage]\nhide = [\"/swap\"]\n").unwrap();
        assert_eq!(c.bar.pin, "gpu.temp");
        assert_eq!(c.bar.namespace, "waybar");
        assert_eq!(c.storage.hide, vec!["/swap".to_string()]);
        assert_eq!(c.lamp.disk_warn, 85.0);
    }

    #[test]
    fn temperatures_follow_the_hardware() {
        let t = LampConfig::default();
        // A Samsung 990 PRO reports an 81.85°C warning temperature.
        assert_eq!(
            t.drive_temp(Some(81.85)),
            TempLimit {
                warn: 71.85,
                act: 81.85
            }
        );
        // Nothing reported: the old fixed thresholds.
        assert_eq!(
            t.gpu_temp(None),
            TempLimit {
                warn: 83.0,
                act: 90.0
            }
        );
        // A key the user set wins, and warn never passes act.
        let t = Config::parse("[lamp]\ncpu_temp_act = 80\n").unwrap().lamp;
        assert_eq!(
            t.cpu_temp(Some(95.0)),
            TempLimit {
                warn: 80.0,
                act: 80.0
            }
        );
    }

    #[test]
    fn a_wrong_key_costs_only_itself() {
        let (c, p) = Config::read(
            "[lamp]\ndisk_warn = 10\ndisk_wran = 80\nattack = \"soon\"\n[bar]\npin = \"cpu\"\n[lmap]\na = 1\nb = 2\n",
        );
        let c = c.unwrap();
        assert_eq!(c.lamp.disk_warn, 10.0);
        assert_eq!(c.lamp.attack, 10.0);
        assert_eq!(c.bar.pin, "cpu");
        assert_eq!(p.0.len(), 3, "{p:?}");
        let text = p.text().unwrap();
        assert!(
            text.contains("lamp.disk_wran: unknown field `disk_wran`"),
            "{text}"
        );
        assert!(text.contains("lamp.attack: "), "{text}");
        assert!(text.contains("lmap: unknown field"), "{text}");
        assert!(first_problem(&text).ends_with("(and 2 more)"));
        assert!(!first_problem(&text).contains("expected"));
    }

    #[test]
    fn a_fine_config_has_no_problems() {
        let (c, p) = Config::read("[drawer]\nwidth = 500\n");
        assert_eq!(c.unwrap().drawer.width, 500.0);
        assert_eq!(p.text(), None);
        assert_eq!(Config::read("").1.text(), None);
    }

    #[test]
    fn broken_toml_is_not_a_config() {
        let (c, p) = Config::read("[lamp\ndisk_warn = 10\n");
        assert!(c.is_none());
        assert!(first_problem(&p.text().unwrap()).starts_with("TOML parse error"));
    }

    #[test]
    fn values_that_mean_nothing_are_said() {
        let (_, p) = Config::read(
            "[bar]\npin = \"cpu.tmp\"\n[network]\nunits = \"bitz\"\n[drawer]\ntabs = [\"machine\", \"foo\"]\n[lamp]\ndisk_warn = 99\ndisk_act = 50\n",
        );
        assert_eq!(p.0.len(), 4, "{p:?}");
        assert!(p.0[0].contains("`cpu.tmp` is not one of none, cpu"));
    }

    #[test]
    fn ignored_theme_keys_still_parse() {
        let (c, p) = Config::read(
            "[theme]\nfrom = \"waybar\"\naccent = \"#88c0d0\"\nfont = \"JetBrains Mono\"\n",
        );
        assert_eq!(p.text(), None);
        assert_eq!(c.unwrap().theme.font.as_deref(), Some("JetBrains Mono"));
    }

    #[test]
    fn typos_are_errors() {
        assert!(Config::parse("[bar]\npinn = \"cpu\"\n").is_err());
    }

    #[test]
    fn token_is_never_leaked_in_errors() {
        let (_, p) = Config::read("[remote]\ntoken = hunter2-secret\n");
        let text = p.text().unwrap();
        assert!(!text.contains("hunter2-secret"), "{text}");
        assert!(text.contains("token"), "{text}");

        let (_, p) = Config::read("[remote]\ntoken = 123456789\n");
        let text = p.text().unwrap();
        assert!(!text.contains("123456789"), "{text}");
        assert!(text.contains("must be a quoted string"), "{text}");

        let (_, p) = Config::read(
            "[[remote.hosts]]\nname = \"rime\"\naddr = \"10.0.0.1\"\ntoken = 987654321\n",
        );
        let text = p.text().unwrap();
        assert!(!text.contains("987654321"), "{text}");
        assert!(text.contains("must be a quoted string"), "{text}");
    }

    #[test]
    fn host_typo_keeps_other_hosts_and_valid_fields() {
        let (c, p) = Config::read(
            "[[remote.hosts]]\nname = \"a\"\naddr = \"10.0.0.1\"\ntoken = \"t1\"\n\n[[remote.hosts]]\nname = \"b\"\naddr = \"10.0.0.2\"\ntoken = \"t2\"\nsleps = true\n",
        );
        let c = c.unwrap();
        assert_eq!(c.remote.hosts.len(), 2);
        assert_eq!(c.remote.hosts[0].name, "a");
        assert_eq!(c.remote.hosts[1].name, "b");
        assert!(!c.remote.hosts[1].sleeps);
        let text = p.text().unwrap();
        assert!(text.contains("remote.hosts[1].sleps"), "{text}");
    }

    #[test]
    fn invalid_enum_values_reset_to_defaults_and_bad_hosts_are_dropped() {
        let (c, p) = Config::read(
            "[bar]\npin = \"bogus\"\n[drawer]\ntabs = [\"machine\", \"foo\"]\n[[remote.hosts]]\nname = \"\"\naddr = \"10.0.0.1\"\n[[remote.hosts]]\nname = \"a\"\naddr = \"10.0.0.2\"\n[[remote.hosts]]\nname = \"a\"\naddr = \"10.0.0.3\"\n",
        );
        let c = c.unwrap();
        assert_eq!(c.bar.pin, "none");
        assert_eq!(c.drawer.tabs, vec!["machine".to_string()]);
        assert_eq!(c.remote.hosts.len(), 1);
        assert_eq!(c.remote.hosts[0].addr, "10.0.0.2");
        assert!(p.0.len() >= 4, "{p:?}");
    }

    #[test]
    fn unreadable_config_keeps_previous_and_reports_error() {
        let root = std::env::temp_dir().join(format!("rh-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("config.toml");
        std::fs::write(&file, b"# comment \xe9\n[bar]\npin = \"cpu\"\n").unwrap();
        let mut prev = Config::default();
        prev.bar.pin = "memory".into();
        let (cfg, err) = Config::load_over_path(&file, &prev);
        assert_eq!(cfg.bar.pin, "memory");
        assert!(err
            .as_deref()
            .is_some_and(|e| e.contains("cannot read config")));

        // Missing file resets to defaults with no error.
        let (cfg, err) = Config::load_over_path(&root.join("missing.toml"), &prev);
        assert_eq!(cfg, Config::default());
        assert_eq!(err, None);
        assert!(cfg.remote.switchyard);
        let (cfg, p) =
            Config::read("[remote]\nswitchyard = false\nswitchyard_socket = \"/tmp/yard.sock\"\n");
        let cfg = cfg.unwrap();
        assert_eq!(p.text(), None);
        assert!(!cfg.remote.switchyard);
        assert_eq!(
            cfg.remote.switchyard_socket.as_deref(),
            Some("/tmp/yard.sock")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
