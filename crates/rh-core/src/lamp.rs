//! The bar lamp: one color for the whole machine. Calm unless something
//! needs you, with every reason listed so the drawer can say why.
//!
//! Two layers. `evaluate` is pure: it turns one snapshot into reasons, each
//! with the level its rule gives right now. `LampState` sits on top in the
//! daemon and gives the light an envelope, so it does not chatter:
//!
//! - Hysteresis: a level holds until its value drops a margin under the line
//!   that raised it (3°C, one point of disk, two points of pressure).
//! - Attack: a temperature must stay past its heads-up line for `attack`
//!   seconds, and at its limit for `sustain` seconds, before the lamp rises.
//!   CPUs boost until they reach their limit, so touching it is normal; sitting
//!   there is throttling. A part that says it is throttling skips the wait.
//! - Release: a condition must stay clear for `release` seconds before the
//!   lamp falls.

use crate::config::LampConfig;
use crate::model::{DiskKind, Lamp, Level, Reason, Snapshot, TempLimit};
use std::collections::HashMap;

/// How far under a line a value must fall before the level it raised clears.
pub(crate) const TEMP_MARGIN: f32 = 3.0;
const DISK_MARGIN: f32 = 1.0;
/// How far past `disk_ample_gb` (GiB) free space must grow to clear.
const AMPLE_MARGIN: f32 = 5.0;
const PRESSURE_MARGIN: f32 = 2.0;
const FREE_MARGIN: f32 = 1.0;

/// How the keys of reasons that came from other machines start.
pub const REMOTE_KEY: &str = "remote:";

/// What `unwatched` calls audio dropouts.
pub const DROPOUTS: &str = "audio dropouts";
/// What `unwatched` calls machines whose lamps cannot be read right now.
pub const OTHER_MACHINES: &str = "other machines";

/// Bad frames per minute on one link before it is worth a light.
const LINK_ERRORS: u64 = 10;
/// Down-and-up cycles per minute before a link counts as flapping.
const LINK_FLAPS: u64 = 2;

/// Percent of a drive's rated writes used before it is worth replacing.
pub const DRIVE_WORN: f32 = 90.0;

/// What kind of rule raised a reason, which sets its attack times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A temperature: heads-up after `attack`, act after `sustain`.
    Temp,
    /// Already averaged or slow to change (disk use, PSI, a throttle report):
    /// no attack.
    Steady,
}

/// One rule's verdict on one snapshot.
#[derive(Debug, Clone, PartialEq)]
struct Raw {
    reason: Reason,
    kind: Kind,
}

/// The level of `value` against `warn` and `act`, holding `prev` until the
/// value falls `margin` under the line that raised it.
fn classify(value: f32, warn: f32, act: f32, prev: Level, margin: f32) -> Level {
    if value >= act || (prev == Level::Act && value >= act - margin) {
        Level::Act
    } else if value >= warn || (prev >= Level::HeadsUp && value >= warn - margin) {
        Level::HeadsUp
    } else {
        Level::Calm
    }
}

struct Rules<'a> {
    out: Vec<Raw>,
    prev: &'a dyn Fn(&str) -> Level,
    has_prev: bool,
    key_buf: String,
}

fn fullness_rank(pct: f32, free_zero: bool) -> u64 {
    if free_zero || pct >= 99.5 {
        4
    } else if pct >= 98.0 {
        3
    } else if pct >= 95.0 {
        2
    } else if pct >= 90.0 {
        1
    } else {
        0
    }
}

impl Rules<'_> {
    fn push(&mut self, key: String, level: Level, rank: u64, tab: &str, text: String, kind: Kind) {
        if level == Level::Calm {
            return;
        }
        self.out.push(Raw {
            reason: Reason {
                level,
                rank,
                text,
                tab: tab.into(),
                key,
            },
            kind,
        });
    }

    fn prev_key(&self, key: &str) -> Level {
        if self.has_prev {
            (self.prev)(key)
        } else {
            Level::Calm
        }
    }

    /// Formats `prefix` + `suffix` into `key_buf` for lookup only when needed.
    fn prev_joined(&mut self, prefix: &str, suffix: &str) -> Level {
        if !self.has_prev {
            return Level::Calm;
        }
        self.key_buf.clear();
        self.key_buf.push_str(prefix);
        self.key_buf.push_str(suffix);
        (self.prev)(&self.key_buf)
    }

    /// A temperature at or past its heads-up line, said against the limit so
    /// the number means something.
    fn hot(
        &mut self,
        prefix: &str,
        suffix: &str,
        tab: &str,
        name: &str,
        temp: f32,
        limit: TempLimit,
    ) {
        if temp
            .partial_cmp(&(limit.warn.min(limit.act) - TEMP_MARGIN))
            .is_none_or(|o| o.is_lt())
        {
            return;
        }
        let was = if suffix.is_empty() {
            self.prev_key(prefix)
        } else {
            self.prev_joined(prefix, suffix)
        };
        let level = classify(temp, limit.warn, limit.act, was, TEMP_MARGIN);
        if level == Level::Calm {
            return;
        }
        let key = if suffix.is_empty() {
            prefix.to_string()
        } else {
            self.key_buf.clear();
            self.key_buf.push_str(prefix);
            self.key_buf.push_str(suffix);
            self.key_buf.clone()
        };
        let rank = ((temp - limit.act).max(0.0) / 5.0) as u64;
        let text = format!("{name} is at {temp:.0}°C (limit {:.0}°C)", limit.act);
        self.push(key, level, rank, tab, text, Kind::Temp);
    }
}

/// Who is heating the CPU, when one app does most of the work: " · mostly
/// plos-origins build, which yields". The key stays `cpu.temp`, so history
/// sees no new event when the name changes.
fn append_heat_source(out: &mut String, s: &Snapshot) {
    let mut top = None;
    let mut all = 0.0f32;
    for a in &s.cpu_apps {
        if a.gone {
            continue;
        }
        if top.is_none() {
            top = Some(a);
        }
        all += a.recent;
    }
    let Some(top) = top else {
        return;
    };
    if top.recent < 0.5 || top.recent * 2.0 < all {
        return;
    }
    out.push_str(" · mostly ");
    out.push_str(&top.name);
    if top.yields {
        out.push_str(", which yields");
    }
}

fn rules(s: &Snapshot, t: &LampConfig, has_prev: bool, prev: &dyn Fn(&str) -> Level) -> Vec<Raw> {
    let mut r = Rules {
        out: vec![],
        prev,
        has_prev,
        key_buf: String::new(),
    };
    let m = &s.machine;

    for disk in &s.disks {
        if disk.kind == DiskKind::OnDemand {
            continue;
        }
        for fs in &disk.filesystems {
            let mount = fs.mounts.first().map(String::as_str).unwrap_or(&fs.source);
            if fs.turned_readonly {
                r.push(
                    format!("ro:{mount}"),
                    Level::Act,
                    0,
                    "storage",
                    format!("{mount} turned read-only: an error stopped the kernel writing to it"),
                    Kind::Steady,
                );
            }
            if disk.kind == DiskKind::Local && fs.stale {
                r.push(
                    format!("fs.stale:{mount}"),
                    Level::HeadsUp,
                    0,
                    "storage",
                    format!("{mount} is {}", fs.stale_text()),
                    Kind::Steady,
                );
            }
            if (disk.kind != DiskKind::Local && fs.stale) || fs.readonly || fs.total == 0 {
                continue;
            }
            let disk_floor = t.disk_warn.min(t.disk_act) - DISK_MARGIN;
            if let Some(pct) = fs.inodes_pct() {
                if pct >= disk_floor {
                    let was = r.prev_joined("inodes:", mount);
                    let level = classify(pct, t.disk_warn, t.disk_act, was, DISK_MARGIN);
                    if level != Level::Calm {
                        r.push(
                            format!("inodes:{mount}"),
                            level,
                            fullness_rank(pct, fs.inodes_free == 0),
                            "storage",
                            format!("{mount} has used {pct:.0}% of its inodes (files it can hold)"),
                            Kind::Steady,
                        );
                    }
                }
            }
            let pct = fs.used_pct();
            if pct >= disk_floor {
                let was = r.prev_joined("fs:", mount);
                let mut level = classify(pct, t.disk_warn, t.disk_act, was, DISK_MARGIN);
                let free = fs.avail as f32 / (1u64 << 30) as f32;
                let margin = if was > Level::Calm { AMPLE_MARGIN } else { 0.0 };
                if t.disk_ample_gb > 0.0
                    && level == Level::HeadsUp
                    && free >= t.disk_ample_gb + margin
                {
                    level = Level::Calm;
                }
                if level != Level::Calm {
                    r.push(
                        format!("fs:{mount}"),
                        level,
                        fullness_rank(pct, fs.avail == 0),
                        "storage",
                        format!("{mount} is {pct:.0}% full"),
                        Kind::Steady,
                    );
                }
            }
        }
    }
    // By drive and not by disk above: a pool's or an array's members, and a
    // drive nothing is mounted from, get as hot as any other.
    for d in &m.drives {
        r.hot(
            "drive:",
            &d.name,
            "storage",
            d.model.as_deref().unwrap_or(&d.name),
            d.temp,
            t.drive_temp(d.limit),
        );
    }

    for a in &m.health.arrays {
        r.push(
            a.key.clone(),
            a.level,
            a.rank,
            "storage",
            a.text.clone(),
            Kind::Steady,
        );
    }
    if m.health.oom_kills > 0 {
        let n = m.health.oom_kills;
        let what = if n == 1 { "process" } else { "processes" };
        r.push(
            "mem.oom".into(),
            Level::HeadsUp,
            m.health.oom_total.max(n),
            "machine",
            format!("the kernel killed {n} {what} for memory in the last 10 minutes"),
            Kind::Steady,
        );
    }
    // The kernel's count above leaves these out: systemd-oomd kills with
    // plain signals. Ranked by when, so a later kill ends an acknowledgement.
    for k in &m.health.oomd {
        let (whose, word) = if k.user {
            ("user", "your ")
        } else {
            ("system", "")
        };
        r.push(
            format!("mem.oomd:{whose}:{}", k.unit),
            Level::HeadsUp,
            k.at as u64,
            "machine",
            format!("systemd-oomd killed {word}{} to free memory", k.unit),
            Kind::Steady,
        );
    }
    for c in &m.health.crashes {
        let times = match c.times {
            0 | 1 => String::new(),
            n => format!(" {n} times in the last day"),
        };
        r.push(
            format!("crash:{}", c.exe),
            Level::HeadsUp,
            c.at as u64,
            "machine",
            format!("{} crashed{times} ({})", c.name(), c.signal_name()),
            Kind::Steady,
        );
    }
    for d in &m.health.smart {
        let name = d.model.as_deref().unwrap_or(&d.name);
        let mut say = |rule: &str, level: Level, rank: u64, text: String| {
            r.push(
                format!("smart.{rule}:{}", d.name),
                level,
                rank,
                "storage",
                text,
                Kind::Steady,
            );
        };
        if d.dead {
            say(
                "dead",
                Level::Act,
                0,
                format!("{name} stopped answering: the kernel gave up on it"),
            );
        }
        if d.failing {
            let why = if d.why.is_empty() {
                String::new()
            } else {
                format!(" ({})", d.why)
            };
            say(
                "failing",
                Level::Act,
                0,
                format!("{name} says it is failing{why}: copy what is on it"),
            );
        }
        if let Some(n) = d.media_errors.filter(|n| *n > 0) {
            let what = if n == 1 { "error" } else { "errors" };
            say(
                "media",
                Level::HeadsUp,
                n,
                format!("{name} has logged {n} media {what}"),
            );
        }
        if let Some(w) = d.wear.filter(|w| *w >= DRIVE_WORN) {
            say(
                "wear",
                Level::HeadsUp,
                (w / 5.0) as u64,
                format!("{name} has used {w:.0}% of its rated writes"),
            );
        }
    }
    for u in &m.health.units {
        let (whose, word) = if u.user {
            ("user", "your unit ")
        } else {
            ("system", "")
        };
        r.push(
            format!("unit:{whose}:{}", u.name),
            Level::HeadsUp,
            0,
            "machine",
            format!("{word}{} failed", u.name),
            Kind::Steady,
        );
    }

    if let Some(b) = s.updates.reboot.as_ref().filter(|_| t.reboot) {
        // A replaced kernel breaks more than a replaced driver, so it ends
        // an acknowledgement of one.
        let rank = u64::from(b.what != "nvidia");
        r.push(
            "reboot".into(),
            Level::HeadsUp,
            rank,
            // Without pacman there is no Updates tab to open.
            if s.updates.supported {
                "updates"
            } else {
                "machine"
            },
            format!("Reboot due: {}", b.text()),
            Kind::Steady,
        );
    }

    for f in &s.updates.security.packages {
        let Some(first) = f.exploited.first() else {
            continue;
        };
        let more = match f.exploited.len() {
            1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        r.push(
            format!("update.exploited:{}", f.name),
            Level::Act,
            f.exploited.len() as u64,
            "updates",
            format!(
                "Update {}: it fixes a bug attackers use ({}{more})",
                f.name, first.cve
            ),
            Kind::Steady,
        );
    }

    if let Some(run) = s
        .updates
        .run
        .as_ref()
        .filter(|r| r.state == crate::model::RunState::Waiting)
    {
        let mut text = "Update waits on you".to_string();
        if !run.asks.is_empty() {
            text.push_str(": ");
            text.push_str(&run.asks);
        }
        r.push(
            "update.waits".into(),
            Level::HeadsUp,
            0,
            "updates",
            text,
            Kind::Steady,
        );
    }

    if let Some(temp) = m.cpu.temp {
        r.hot(
            "cpu.temp",
            "",
            "machine",
            "CPU",
            temp,
            t.cpu_temp(m.cpu.temp_limit),
        );
        if let Some(raw) = r.out.last_mut().filter(|raw| raw.reason.key == "cpu.temp") {
            append_heat_source(&mut raw.reason.text, s);
        }
    }
    if m.cpu.throttling {
        r.push(
            "cpu.throttle".into(),
            Level::Act,
            0,
            "machine",
            "CPU is slowing itself down for heat".into(),
            Kind::Steady,
        );
    }
    for g in &m.gpus {
        let gid = g.key_id();
        if let Some(temp) = g.temp {
            r.hot(
                "gpu:",
                gid,
                "machine",
                &g.name,
                temp,
                t.gpu_temp(g.temp_limit),
            );
        }
        if g.throttling {
            r.push(
                format!("gpu.throttle:{gid}"),
                Level::Act,
                0,
                "machine",
                format!("{} is slowing itself down for heat", g.name),
                Kind::Steady,
            );
        }
    }

    if m.memory.total > 0 {
        let free = m.memory.available as f32 / m.memory.total as f32 * 100.0;
        // Lower is worse: classify how far under the line it is.
        if -free >= -t.mem_free_act - FREE_MARGIN {
            let level = classify(
                -free,
                f32::INFINITY,
                -t.mem_free_act,
                r.prev_key("mem.free"),
                FREE_MARGIN,
            );
            if level != Level::Calm {
                let rank = if free < 1.0 {
                    3
                } else if free < 2.0 {
                    2
                } else if free < 3.0 {
                    1
                } else {
                    0
                };
                r.push(
                    "mem.free".to_string(),
                    level,
                    rank,
                    "machine",
                    format!("only {free:.0}% of memory is free"),
                    Kind::Steady,
                );
            }
        }
    }
    if let Some(p) = m.pressure.memory {
        if p.full10 >= t.mem_pressure_act - PRESSURE_MARGIN
            || p.some60 >= t.mem_pressure_warn - PRESSURE_MARGIN
        {
            let was = r.prev_key("mem.pressure");
            let act = classify(
                p.full10,
                f32::INFINITY,
                t.mem_pressure_act,
                was,
                PRESSURE_MARGIN,
            );
            if act == Level::Act {
                r.push(
                    "mem.pressure".to_string(),
                    Level::Act,
                    (p.full10 / 25.0) as u64,
                    "machine",
                    format!(
                        "everything is stalling on memory ({:.0}% of the last 10 s)",
                        p.full10
                    ),
                    Kind::Steady,
                );
            } else {
                let level = classify(
                    p.some60,
                    t.mem_pressure_warn,
                    f32::INFINITY,
                    was.min(Level::HeadsUp),
                    PRESSURE_MARGIN,
                );
                if level != Level::Calm {
                    r.push(
                        "mem.pressure".to_string(),
                        level,
                        0,
                        "machine",
                        format!(
                            "tasks are waiting on memory ({:.0}% of the last minute)",
                            p.some60
                        ),
                        Kind::Steady,
                    );
                }
            }
        }
    }
    // Links: a cable that renegotiated down, bad frames, a link that flaps.
    let tablet = s.tablet;
    for l in &m.network.links {
        if !l.up {
            continue;
        }
        if let (Some(s), Some(best)) = (l.speed, l.best_speed) {
            // Tablet says this one better, so while it is there it is the
            // only one to say it. The same goes for the route below.
            if s < best && !tablet {
                r.push(
                    format!("link.speed:{}", l.name),
                    Level::HeadsUp,
                    best.saturating_sub(s) as u64,
                    "network",
                    format!(
                        "{} linked at {} (it had {}): check the cable",
                        l.name,
                        crate::collect::net::speed(s),
                        crate::collect::net::speed(best)
                    ),
                    Kind::Steady,
                );
            }
        }
        if l.errors_minute >= LINK_ERRORS {
            r.push(
                format!("link.errors:{}", l.name),
                Level::HeadsUp,
                0,
                "network",
                format!(
                    "{} saw {} bad frames in the last minute",
                    l.name, l.errors_minute
                ),
                Kind::Steady,
            );
        }
        if l.flaps_minute >= LINK_FLAPS {
            r.push(
                format!("link.flaps:{}", l.name),
                Level::HeadsUp,
                0,
                "network",
                format!(
                    "{} dropped its link {} times in the last minute",
                    l.name, l.flaps_minute
                ),
                Kind::Steady,
            );
        }
    }

    // The way out: route, router, internet, DNS. Each is said once, at the
    // first hop that fails.
    let n = &m.network;
    if n.probed && n.route.is_none() && n.links.iter().any(|l| l.up) {
        if !tablet {
            r.push(
                "net.route".into(),
                Level::HeadsUp,
                0,
                "network",
                "no default route: nothing can leave this machine".into(),
                Kind::Steady,
            );
        }
    } else if let Some(g) = n.gateway.as_ref().filter(|g| !g.ok && g.ever) {
        r.push(
            "net.gateway".into(),
            Level::HeadsUp,
            0,
            "network",
            format!("the router ({}) is not answering", g.target),
            Kind::Steady,
        );
    } else if let Some(i) = n.internet.as_ref().filter(|i| {
        // One that has never answered may just be where ping is filtered,
        // unless DNS fails as well.
        !i.ok && (i.ever || n.dns.as_ref().is_some_and(|d| !d.ok))
    }) {
        let text = if n.gateway.as_ref().is_some_and(|g| g.ok) {
            format!(
                "the router answers but the internet ({}) does not",
                i.target
            )
        } else {
            format!("the internet ({}) is not answering", i.target)
        };
        r.push(
            "net.internet".into(),
            Level::HeadsUp,
            0,
            "network",
            text,
            Kind::Steady,
        );
    } else if let Some(d) = n.dns.as_ref().filter(|d| !d.ok) {
        r.push(
            "net.dns".into(),
            Level::HeadsUp,
            0,
            "network",
            format!("the internet answers but DNS cannot find {}", d.target),
            Kind::Steady,
        );
    }

    if n.tailscale
        .as_ref()
        .is_some_and(|t| t.state == "NeedsLogin")
    {
        r.push(
            "net.tailscale".into(),
            Level::HeadsUp,
            0,
            "network",
            "Tailscale needs you to log in again".into(),
            Kind::Steady,
        );
    }

    // Other machines: their lamp lights this one, under their name. A host
    // that answered before and stopped, or rejected our token, or never
    // answered past the grace period, is a heads-up of its own.
    // One that Switchyard cannot tell us about gets no reasons, and is listed
    // as not watched instead.
    for h in s.remotes.iter().filter(|h| !h.unseen) {
        if h.auth_failed {
            r.push(
                format!("{REMOTE_KEY}{}:auth", h.name),
                Level::HeadsUp,
                0,
                "network",
                format!("{} rejected our token", h.name),
                Kind::Steady,
            );
        } else if h.online {
            if h.blind {
                r.push(
                    format!("{REMOTE_KEY}{}:blind", h.name),
                    Level::HeadsUp,
                    0,
                    "network",
                    format!("{} cannot read its own sensors", h.name),
                    Kind::Steady,
                );
            }
            if h.stale {
                r.push(
                    format!("{REMOTE_KEY}{}:stale", h.name),
                    Level::HeadsUp,
                    0,
                    "network",
                    format!("{} stopped updating its lamp", h.name),
                    Kind::Steady,
                );
            }
            for x in &h.reasons {
                // A daemon from before keys still says which by its words.
                let key = if x.key.is_empty() { &x.text } else { &x.key };
                r.push(
                    format!("{REMOTE_KEY}{}:{key}", h.name),
                    x.level,
                    x.rank,
                    "network",
                    format!("{}: {}", h.name, x.text),
                    Kind::Steady,
                );
            }
        } else if (h.ever || h.overdue) && !h.sleeps {
            r.push(
                format!("{REMOTE_KEY}{}", h.name),
                Level::HeadsUp,
                0,
                "network",
                format!("{} is not answering", h.name),
                Kind::Steady,
            );
        }
    }

    // Fans are noise in the take: worth a light only while recording.
    if s.session.is_some() {
        let mut loud: Vec<String> = m
            .fans
            .iter()
            .filter(|f| f.rpm >= t.fan_loud_rpm)
            .map(|f| format!("{} {} RPM", f.name, f.rpm))
            .collect();
        loud.extend(m.gpus.iter().filter_map(|g| {
            let f = g.fan?;
            (f >= t.fan_loud_pct).then(|| format!("{} fan {f:.0}%", g.name))
        }));
        if !loud.is_empty() {
            r.push(
                "fans.loud".into(),
                Level::HeadsUp,
                0,
                "machine",
                format!("fans are loud: {}", loud.join(", ")),
                Kind::Temp,
            );
        }
    }

    // Dropouts matter while recording; outside a session a stray xrun from a
    // Bluetooth headset is not worth a light.
    if s.session.is_some() {
        if let Some(g) = &s.audio.graph {
            if g.xruns_minute > 0 {
                let n = g.xruns_minute;
                let what = if n == 1 { "dropout" } else { "dropouts" };
                r.push(
                    "audio.xruns".into(),
                    Level::HeadsUp,
                    0,
                    "machine",
                    format!("{n} audio {what} in the last minute"),
                    Kind::Steady,
                );
            }
        }
    }
    r.out
}

/// Deduplicates reasons that share a key, keeping the highest `(level, rank)`
/// while preserving rule order.
fn merge_raws(raws: Vec<Raw>) -> Vec<Raw> {
    if raws.len() <= 1 {
        return raws;
    }
    let mut out: Vec<Raw> = Vec::with_capacity(raws.len());
    if raws.len() <= 12 {
        for r in raws {
            if let Some(prev) = out.iter_mut().find(|o| o.reason.key == r.reason.key) {
                if (r.reason.level, r.reason.rank) > (prev.reason.level, prev.reason.rank) {
                    *prev = r;
                }
            } else {
                out.push(r);
            }
        }
        return out;
    }
    let mut index: HashMap<String, usize> = HashMap::with_capacity(raws.len());
    for r in raws {
        if let Some(&i) = index.get(&r.reason.key) {
            let prev = &out[i].reason;
            if (r.reason.level, r.reason.rank) > (prev.level, prev.rank) {
                out[i] = r;
            }
        } else {
            index.insert(r.reason.key.clone(), out.len());
            out.push(r);
        }
    }
    out
}

fn lamp_of_sorted(s: &Snapshot, reasons: Vec<Reason>) -> Lamp {
    let level = reasons.first().map(|x| x.level).unwrap_or(Level::Calm);
    let (unwatched, blind) = unwatched(s);
    Lamp {
        level,
        reasons,
        unwatched,
        blind,
        ..Default::default()
    }
}

fn lamp_of(s: &Snapshot, mut reasons: Vec<Reason>) -> Lamp {
    reasons.sort_by_key(|x| std::cmp::Reverse(x.level));
    lamp_of_sorted(s, reasons)
}

/// What every machine should have a reading of and this one gave none, and
/// whether that is everything.
fn unwatched(s: &Snapshot) -> (Vec<String>, bool) {
    let m = &s.machine;
    let has = [
        ("memory", m.memory.total > 0),
        ("memory pressure", m.pressure.memory.is_some()),
        ("CPU temperature", m.cpu.temp.is_some()),
        (
            "disks",
            s.disks
                .iter()
                .any(|d| d.kind == DiskKind::Local && d.filesystems.iter().any(|f| f.total > 0)),
        ),
    ];
    let mut missing: Vec<String> = has
        .iter()
        .filter(|(_, ok)| !ok)
        .map(|(n, _)| n.to_string())
        .collect();
    let blind = missing.len() == has.len();
    if m.health.units_unwatched {
        missing.push("units".to_string());
    }
    // A disk with nothing to say how hot it is: SATA needs the drivetemp
    // module, and a virtual disk has no sensor.
    if !missing.iter().any(|n| n == "disks") && m.drives.is_empty() {
        missing.push("drive temperature".to_string());
    }
    missing.extend(m.unread.iter().cloned());
    if s.remotes.iter().any(|h| h.unseen) {
        missing.push(OTHER_MACHINES.to_string());
    }
    (missing, blind)
}

/// Works out the lamp from one snapshot, with no memory of earlier ones.
/// Pure, so the rules are easy to test; `rh status` without a daemon uses it.
pub fn evaluate(s: &Snapshot, t: &LampConfig) -> Lamp {
    lamp_of(
        s,
        merge_raws(rules(s, t, false, &|_| Level::Calm))
            .into_iter()
            .map(|r| r.reason)
            .collect(),
    )
}

/// One rule's envelope.
#[derive(Debug, Clone, Default)]
struct Track {
    /// What the lamp shows for this rule.
    shown: Level,
    /// The rule's own level on the last sample (hysteresis input).
    raw: Level,
    /// When the raw level first reached heads-up and act, while it has.
    above: [Option<f64>; 2],
    /// When the raw level last dropped under heads-up and act, while it has.
    below: [Option<f64>; 2],
    /// The latest words for this rule, kept while the lamp releases.
    reason: Option<Reason>,
    /// Generation marker for the current `update_at` call.
    seen_gen: u64,
    /// Highest `(level, rank)` raw seen in the current generation.
    pending: Option<Raw>,
}

fn slot(l: Level) -> Option<usize> {
    match l {
        Level::Calm => None,
        Level::HeadsUp => Some(0),
        Level::Act => Some(1),
    }
}

/// The lamp with an envelope: hysteresis, attack and release. The daemon keeps
/// one and feeds it every snapshot.
#[derive(Debug, Default)]
pub struct LampState {
    tracks: HashMap<String, Track>,
    gen: u64,
}

impl LampState {
    pub fn new() -> LampState {
        LampState::default()
    }

    /// The lamp for this snapshot, evaluated using `s.now` as the clock.
    pub fn update(&mut self, s: &Snapshot, t: &LampConfig) -> Lamp {
        self.update_at(s, t, s.now)
    }

    /// The lamp for this snapshot, evaluated against monotonic seconds `now`
    /// so wall-clock steps do not freeze release or skip attack/sustain.
    pub fn update_at(&mut self, s: &Snapshot, t: &LampConfig, now: f64) -> Lamp {
        let raws = {
            let tracks = &self.tracks;
            rules(s, t, !tracks.is_empty(), &|k| {
                tracks.get(k).map(|tr| tr.raw).unwrap_or_default()
            })
        };
        if raws.is_empty() && self.tracks.is_empty() {
            return lamp_of_sorted(s, vec![]);
        }
        self.gen = self.gen.wrapping_add(1);
        let gen = self.gen;
        for r in raws {
            if let Some(tr) = self.tracks.get_mut(&r.reason.key) {
                if tr.seen_gen == gen {
                    if let Some(prev) = &tr.pending {
                        if (r.reason.level, r.reason.rank) > (prev.reason.level, prev.reason.rank) {
                            tr.pending = Some(r);
                        }
                    }
                } else {
                    tr.seen_gen = gen;
                    tr.pending = Some(r);
                }
            } else {
                let key = r.reason.key.clone();
                self.tracks.insert(
                    key,
                    Track {
                        seen_gen: gen,
                        pending: Some(r),
                        ..Default::default()
                    },
                );
            }
        }
        let mut out = Vec::with_capacity(self.tracks.len());
        self.tracks.retain(|_, tr| {
            let raw = if tr.seen_gen == gen {
                tr.pending.take()
            } else {
                None
            };
            let level = raw.as_ref().map_or(Level::Calm, |r| r.reason.level);
            let kind = raw.as_ref().map_or(Kind::Steady, |r| r.kind);
            tr.raw = level;
            for (i, l) in [Level::HeadsUp, Level::Act].into_iter().enumerate() {
                if level >= l {
                    tr.above[i].get_or_insert(now);
                    tr.below[i] = None;
                } else {
                    tr.above[i] = None;
                    tr.below[i].get_or_insert(now);
                }
            }
            if let Some(r) = raw {
                tr.reason = Some(r.reason);
            }
            let attack = |l: Level| match (kind, l) {
                (Kind::Steady, _) | (_, Level::Calm) => 0.0,
                (Kind::Temp, Level::HeadsUp) => t.attack,
                (Kind::Temp, Level::Act) => t.sustain,
            };
            let held =
                |since: Option<f64>, need: f32| since.is_some_and(|at| now - at >= f64::from(need));
            // Rise to the highest level that has held through its attack.
            let ready = [Level::Act, Level::HeadsUp]
                .into_iter()
                .find(|l| held(tr.above[slot(*l).unwrap()], attack(*l)))
                .unwrap_or(Level::Calm);
            if ready > tr.shown {
                tr.shown = ready;
            }
            // Fall one level at a time once each has stayed clear.
            while let Some(i) = slot(tr.shown) {
                if tr.shown <= ready || !held(tr.below[i], t.release) {
                    break;
                }
                tr.shown = if i == 1 { Level::HeadsUp } else { Level::Calm };
                tr.shown = tr.shown.max(ready);
            }
            if tr.shown == Level::Calm {
                return level != Level::Calm;
            }
            if let Some(r) = &tr.reason {
                out.push(Reason {
                    level: tr.shown,
                    ..r.clone()
                });
            }
            true
        });
        out.sort_by(|a, b| b.level.cmp(&a.level).then_with(|| a.key.cmp(&b.key)));
        lamp_of_sorted(s, out)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::{Disk, Filesystem, Psi};

    fn fs(mount: &str, used: u64, avail: u64) -> Filesystem {
        Filesystem {
            source: "/dev/x".into(),
            fstype: "ext4".into(),
            mounts: vec![mount.into()],
            total: used + avail,
            used,
            avail,
            ..Default::default()
        }
    }

    #[test]
    fn calm_by_default() {
        let mut s = Snapshot::default();
        s.machine.memory.total = 100;
        s.machine.memory.available = 90;
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::Calm);
        assert!(lamp.reasons.is_empty());
        // It says what it could not look at.
        assert_eq!(
            lamp.unwatched,
            ["memory pressure", "CPU temperature", "disks"]
        );
        assert!(!lamp.blind);
        // Nothing read at all (a platform with no collectors) is not calm.
        assert!(evaluate(&Snapshot::default(), &LampConfig::default()).blind);
    }

    #[test]
    fn an_update_for_an_exploited_bug_says_act() {
        use crate::security::{Exploited, Fixes};
        let mut s = Snapshot::default();
        s.updates.security.packages = vec![
            Fixes {
                name: "linux".into(),
                fixes: 257,
                ..Default::default()
            },
            Fixes {
                name: "google-chrome".into(),
                fixes: 3,
                exploited: vec![Exploited {
                    cve: "CVE-2026-1".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ];
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::Act);
        assert_eq!(lamp.reasons.len(), 1);
        let r = &lamp.reasons[0];
        assert_eq!(
            (r.key.as_str(), r.tab.as_str()),
            ("update.exploited:google-chrome", "updates")
        );
        assert_eq!(
            r.text,
            "Update google-chrome: it fixes a bug attackers use (CVE-2026-1)"
        );
    }

    #[test]
    fn an_update_that_waits_on_you_lights_the_lamp() {
        use crate::model::{RunState, UpdateRun};
        let mut s = Snapshot::default();
        s.updates.run = Some(UpdateRun {
            state: RunState::Running,
            asks: "Proceed with installation? [Y/n]".into(),
            ..Default::default()
        });
        assert!(evaluate(&s, &LampConfig::default()).reasons.is_empty());
        s.updates.run.as_mut().unwrap().state = RunState::Waiting;
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::HeadsUp);
        let r = &lamp.reasons[0];
        assert_eq!(
            (r.key.as_str(), r.tab.as_str()),
            ("update.waits", "updates")
        );
        assert_eq!(
            r.text,
            "Update waits on you: Proceed with installation? [Y/n]"
        );
        // How a run ended is the tab's to say, not the lamp's.
        s.updates.run.as_mut().unwrap().state = RunState::Failed;
        assert!(evaluate(&s, &LampConfig::default()).reasons.is_empty());
    }

    #[test]
    fn a_replaced_kernel_asks_for_a_reboot() {
        let mut s = Snapshot::default();
        s.updates.supported = true;
        s.updates.reboot = Some(crate::model::Reboot {
            what: "nvidia".into(),
            running: "620.73.04".into(),
            installed: "620.85.02".into(),
            since: 0.0,
        });
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::HeadsUp);
        let driver = lamp.reasons[0].clone();
        assert_eq!(
            (driver.key.as_str(), driver.tab.as_str()),
            ("reboot", "updates")
        );
        assert_eq!(
            driver.text,
            "Reboot due: NVIDIA driver 620.73.04 is running and 620.85.02 is installed. New apps may not get the GPU until you reboot."
        );
        // Losing the kernel's modules is worse, so it ends an ack.
        s.updates.reboot.as_mut().unwrap().what = "kernel".into();
        let kernel = evaluate(&s, &LampConfig::default()).reasons[0].clone();
        assert!(kernel.rank > driver.rank);
        let off = LampConfig {
            reboot: false,
            ..Default::default()
        };
        assert!(evaluate(&s, &off).reasons.is_empty());
    }

    #[test]
    fn a_hot_cpu_names_who_is_heating_it() {
        let mut s = Snapshot::default();
        s.machine.cpu.temp = Some(93.0);
        s.machine.cpu.temp_limit = Some(95.0);
        let app = |name: &str, recent: f32, yields: bool| crate::model::CpuApp {
            name: name.into(),
            recent,
            yields,
            ..Default::default()
        };
        s.cpu_apps = vec![
            app("plos-origins build", 11.7, true),
            app("Waybar", 0.1, false),
        ];
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(
            lamp.reasons[0].text,
            "CPU is at 93°C (limit 95°C) · mostly plos-origins build, which yields"
        );
        assert_eq!(lamp.reasons[0].key, "cpu.temp");
        // No one app does most of it: the reason stays bare.
        s.cpu_apps = vec![
            app("Kitty", 3.0, false),
            app("Chrome", 2.5, false),
            app("Godot", 2.0, false),
        ];
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.reasons[0].text, "CPU is at 93°C (limit 95°C)");
    }

    #[test]
    fn full_disk_and_hot_cpu() {
        let mut s = Snapshot::default();
        s.disks.push(Disk {
            name: "nvme0n1".into(),
            filesystems: vec![fs("/", 90, 10), fs("/data", 96, 4)],
            ..Default::default()
        });
        s.machine.cpu.temp = Some(87.0);
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::Act);
        assert_eq!(lamp.reasons[0].text, "/data is 96% full");
        assert_eq!(lamp.reasons.len(), 3);
        assert!(lamp.reasons.iter().all(|r| r.level != Level::Calm));
    }

    #[test]
    fn percent_alone_does_not_light_a_big_disk() {
        let gb = 1u64 << 30;
        let disk = |used: u64, avail: u64| {
            let mut s = Snapshot::default();
            s.disks.push(Disk {
                name: "sda".into(),
                filesystems: vec![fs("/data", used * gb, avail * gb)],
                ..Default::default()
            });
            evaluate(&s, &LampConfig::default()).level
        };
        // 85% of 8 TB leaves 1.2 TB; 90% of 1 TB leaves 100 GB.
        assert_eq!(disk(6800, 1200), Level::Calm);
        assert_eq!(disk(900, 100), Level::HeadsUp);
        // Act does not care.
        assert_eq!(disk(7700, 300), Level::Act);
    }

    #[test]
    fn damage_the_kernel_knows_about() {
        let mut s = Snapshot::default();
        let mut ro = fs("/data", 10, 90);
        ro.turned_readonly = true;
        let mut inodes = fs("/srv", 10, 90);
        (inodes.inodes, inodes.inodes_free) = (1000, 20);
        s.disks.push(Disk {
            name: "sda".into(),
            filesystems: vec![ro, inodes],
            ..Default::default()
        });
        let h = &mut s.machine.health;
        h.oom_kills = 2;
        h.arrays.push(crate::model::ArrayHealth {
            key: "array:md0".into(),
            level: Level::Act,
            text: "md0 is degraded: 1 disk missing".into(),
            ..Default::default()
        });
        h.units.push(crate::model::FailedUnit {
            name: "nginx.service".into(),
            ..Default::default()
        });
        h.units.push(crate::model::FailedUnit {
            name: "sync.service".into(),
            user: true,
            ..Default::default()
        });
        let lamp = evaluate(&s, &LampConfig::default());
        let got: Vec<_> = lamp
            .reasons
            .iter()
            .map(|r| (r.level, r.text.as_str()))
            .collect();
        use Level::{Act, HeadsUp};
        assert_eq!(
            got,
            [
                (
                    Act,
                    "/data turned read-only: an error stopped the kernel writing to it"
                ),
                (Act, "/srv has used 98% of its inodes (files it can hold)"),
                (Act, "md0 is degraded: 1 disk missing"),
                (
                    HeadsUp,
                    "the kernel killed 2 processes for memory in the last 10 minutes"
                ),
                (HeadsUp, "nginx.service failed"),
                (HeadsUp, "your unit sync.service failed"),
            ]
        );
    }

    #[test]
    fn stale_shares_and_automounts_do_not_count() {
        let mut s = Snapshot::default();
        let mut share = fs("/home/nate/Rime", 99, 1);
        share.stale = true;
        s.disks.push(Disk {
            name: "//nas/private".into(),
            kind: DiskKind::Network,
            filesystems: vec![share],
            ..Default::default()
        });
        s.disks.push(Disk {
            name: "auto".into(),
            kind: DiskKind::OnDemand,
            filesystems: vec![fs("/mnt", 99, 1)],
            ..Default::default()
        });
        assert_eq!(evaluate(&s, &LampConfig::default()).level, Level::Calm);
    }

    #[test]
    fn temperatures_use_each_part_limit() {
        let mut s = Snapshot::default();
        // 70°C is past the old fixed 65°C, but a 990 PRO warns at 82°C.
        s.machine.drives.push(crate::model::DriveTemp {
            name: "nvme1n1".into(),
            model: Some("Samsung SSD 990 PRO 2TB".into()),
            temp: 70.0,
            limit: Some(81.85),
        });
        s.machine.cpu.temp = Some(87.0);
        s.machine.cpu.temp_limit = Some(95.0);
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::HeadsUp);
        assert_eq!(lamp.reasons.len(), 1);
        assert_eq!(lamp.reasons[0].text, "CPU is at 87°C (limit 95°C)");
        // A 7800X3D throttles at 89°C.
        s.machine.cpu.temp = Some(89.0);
        s.machine.cpu.temp_limit = Some(89.0);
        assert_eq!(evaluate(&s, &LampConfig::default()).level, Level::Act);
    }

    #[test]
    fn a_hot_drive_in_a_pool_lights_the_lamp() {
        let mut s = Snapshot::default();
        // A pool is one disk here, named after itself, with no temperature.
        s.disks.push(Disk {
            name: "tank".into(),
            filesystems: vec![fs("/mnt/tank", 10, 90)],
            ..Default::default()
        });
        let lamp = evaluate(&s, &LampConfig::default());
        assert!(lamp.unwatched.iter().any(|u| u == "drive temperature"));
        s.machine.drives.push(crate::model::DriveTemp {
            name: "sda".into(),
            model: Some("WDC WD120EFBX".into()),
            temp: 75.0,
            limit: None,
        });
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.reasons[0].key, "drive:sda");
        assert!(!lamp.unwatched.iter().any(|u| u == "drive temperature"));
    }

    #[test]
    fn tablet_speaks_for_the_link_and_the_route() {
        let mut s = Snapshot::default();
        s.machine.network.probed = true;
        s.machine.network.links.push(crate::model::Link {
            name: "eno1".into(),
            up: true,
            speed: Some(100),
            best_speed: Some(2500),
            errors_minute: 50,
            ..Default::default()
        });
        let keys = |s: &Snapshot| -> Vec<String> {
            let lamp = evaluate(s, &LampConfig::default());
            lamp.reasons.into_iter().map(|r| r.key).collect()
        };
        assert_eq!(
            keys(&s),
            ["link.speed:eno1", "link.errors:eno1", "net.route"]
        );
        s.tablet = true;
        assert_eq!(keys(&s), ["link.errors:eno1"]);
    }

    #[test]
    fn machines_switchyard_cannot_show_are_not_watched() {
        let mut s = Snapshot::default();
        s.remotes.push(crate::model::RemoteHost {
            name: "rime".into(),
            ever: true,
            unseen: true,
            ..Default::default()
        });
        let lamp = evaluate(&s, &LampConfig::default());
        assert!(lamp.reasons.is_empty());
        assert!(lamp.unwatched.iter().any(|u| u == OTHER_MACHINES));
    }

    #[test]
    fn memory_pressure() {
        let mut s = Snapshot::default();
        s.machine.pressure.memory = Some(Psi {
            some60: 14.0,
            ..Default::default()
        });
        assert_eq!(evaluate(&s, &LampConfig::default()).level, Level::HeadsUp);
        s.machine.pressure.memory = Some(Psi {
            full10: 22.0,
            ..Default::default()
        });
        assert_eq!(evaluate(&s, &LampConfig::default()).level, Level::Act);
    }

    fn at(now: f64, cpu: f32) -> Snapshot {
        let mut s = Snapshot {
            now,
            ..Default::default()
        };
        s.machine.cpu.temp = Some(cpu);
        s.machine.cpu.temp_limit = Some(95.0);
        s
    }

    #[test]
    fn a_boosting_cpu_is_not_an_alarm() {
        // A Zen 5 CPU under a build sits at its 95°C limit by design.
        let t = LampConfig::default();
        let mut l = LampState::new();
        assert_eq!(l.update(&at(0.0, 95.0), &t).level, Level::Calm);
        assert_eq!(l.update(&at(9.0, 95.0), &t).level, Level::Calm);
        let lamp = l.update(&at(10.0, 95.0), &t);
        assert_eq!(lamp.level, Level::HeadsUp);
        assert_eq!(lamp.reasons[0].text, "CPU is at 95°C (limit 95°C)");
        assert_eq!(l.update(&at(29.0, 95.0), &t).level, Level::HeadsUp);
        // Thirty seconds at the limit is throttling.
        assert_eq!(l.update(&at(30.0, 95.0), &t).level, Level::Act);
    }

    #[test]
    fn spikes_do_not_change_the_light() {
        let t = LampConfig::default();
        let mut l = LampState::new();
        l.update(&at(0.0, 60.0), &t);
        assert_eq!(l.update(&at(5.0, 92.0), &t).level, Level::Calm);
        assert_eq!(l.update(&at(10.0, 60.0), &t).level, Level::Calm);
        assert_eq!(l.update(&at(20.0, 60.0), &t).level, Level::Calm);
    }

    #[test]
    fn release_waits_and_hysteresis_holds() {
        let t = LampConfig::default();
        let mut l = LampState::new();
        l.update(&at(0.0, 88.0), &t);
        assert_eq!(l.update(&at(10.0, 88.0), &t).level, Level::HeadsUp);
        // 83°C is under the 85°C line but inside the 3°C margin: still hot.
        assert_eq!(l.update(&at(20.0, 83.0), &t).level, Level::HeadsUp);
        assert_eq!(l.update(&at(100.0, 83.0), &t).level, Level::HeadsUp);
        // Clear of the margin, it releases only after 30 s.
        assert_eq!(l.update(&at(110.0, 70.0), &t).level, Level::HeadsUp);
        assert_eq!(l.update(&at(139.0, 70.0), &t).level, Level::HeadsUp);
        assert_eq!(l.update(&at(140.0, 70.0), &t).level, Level::Calm);
        assert!(l.tracks.is_empty());
    }

    #[test]
    fn a_disk_at_the_line_does_not_flap() {
        let t = LampConfig::default();
        let mut l = LampState::new();
        let disk = |now: f64, used: u64| {
            let mut s = Snapshot {
                now,
                ..Default::default()
            };
            s.disks.push(Disk {
                name: "nvme0n1".into(),
                filesystems: vec![fs("/", used, 1000 - used)],
                ..Default::default()
            });
            s
        };
        assert_eq!(l.update(&disk(0.0, 851), &t).level, Level::HeadsUp);
        for (i, used) in [849, 851, 848, 850].into_iter().enumerate() {
            let lamp = l.update(&disk(5.0 * (i + 1) as f64, used), &t);
            assert_eq!(lamp.level, Level::HeadsUp, "{used}");
        }
        l.update(&disk(30.0, 800), &t);
        assert_eq!(l.update(&disk(60.0, 800), &t).level, Level::Calm);
    }

    #[test]
    fn a_throttle_report_acts_at_once() {
        let t = LampConfig::default();
        let mut l = LampState::new();
        let mut s = at(0.0, 70.0);
        s.machine.cpu.throttling = true;
        let lamp = l.update(&s, &t);
        assert_eq!(lamp.level, Level::Act);
        assert_eq!(lamp.reasons[0].key, "cpu.throttle");
    }

    #[test]
    fn classify_holds_inside_the_margin() {
        assert_eq!(classify(84.0, 85.0, 95.0, Level::Calm, 3.0), Level::Calm);
        assert_eq!(
            classify(84.0, 85.0, 95.0, Level::HeadsUp, 3.0),
            Level::HeadsUp
        );
        assert_eq!(classify(93.0, 85.0, 95.0, Level::Act, 3.0), Level::Act);
        assert_eq!(classify(91.0, 85.0, 95.0, Level::Act, 3.0), Level::HeadsUp);
        assert_eq!(classify(81.0, 85.0, 95.0, Level::Act, 3.0), Level::Calm);
    }

    #[test]
    fn dropouts_count_only_while_recording() {
        let mut s = Snapshot::default();
        s.audio.graph = Some(crate::model::AudioGraph {
            xruns_minute: 2,
            ..Default::default()
        });
        assert_eq!(evaluate(&s, &LampConfig::default()).level, Level::Calm);
        s.session = Some(crate::model::Session::default());
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::HeadsUp);
        assert_eq!(lamp.reasons[0].text, "2 audio dropouts in the last minute");
    }

    #[test]
    fn loud_fans_count_only_while_recording() {
        let mut s = Snapshot::default();
        s.machine.fans.push(crate::model::Fan {
            name: "nct6798 fan2".into(),
            rpm: 2100,
        });
        assert_eq!(evaluate(&s, &LampConfig::default()).level, Level::Calm);
        s.session = Some(crate::model::Session::default());
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.reasons[0].text, "fans are loud: nct6798 fan2 2100 RPM");
    }

    #[test]
    fn a_renegotiated_link_is_a_heads_up() {
        let mut s = Snapshot::default();
        s.machine.network.links.push(crate::model::Link {
            name: "eno1".into(),
            up: true,
            speed: Some(100),
            best_speed: Some(2500),
            errors_minute: 3,
            ..Default::default()
        });
        s.machine.network.route = Some(crate::model::Route::default());
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.reasons.len(), 1);
        assert_eq!(
            lamp.reasons[0].text,
            "eno1 linked at 100 Mb/s (it had 2.5 Gb/s): check the cable"
        );
        assert_eq!(lamp.reasons[0].tab, "network");
    }

    #[test]
    fn the_first_failing_hop_is_named() {
        let reach = |target: &str, ok: bool| crate::model::Reach {
            target: target.into(),
            ok,
            ever: true,
            ..Default::default()
        };
        let mut s = Snapshot::default();
        let n = &mut s.machine.network;
        n.links.push(crate::model::Link {
            name: "eno1".into(),
            up: true,
            ..Default::default()
        });
        n.route = Some(crate::model::Route::default());
        n.probed = true;
        n.gateway = Some(reach("192.168.1.1", true));
        n.internet = Some(reach("1.1.1.1", false));
        n.dns = Some(reach("example.com", false));
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.reasons.len(), 1);
        assert_eq!(
            lamp.reasons[0].text,
            "the router answers but the internet (1.1.1.1) does not"
        );
        // A router that never answered blocks ping; it is not down.
        s.machine.network.gateway = Some(crate::model::Reach {
            ever: false,
            ..reach("192.168.1.1", false)
        });
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.reasons[0].key, "net.internet");
        assert_eq!(
            lamp.reasons[0].text,
            "the internet (1.1.1.1) is not answering"
        );
        // An outside host that never answered, while DNS does, is one where
        // ping is filtered.
        let was = s.clone();
        let n = &mut s.machine.network;
        n.internet.as_mut().unwrap().ever = false;
        n.dns.as_mut().unwrap().ok = true;
        assert!(evaluate(&s, &LampConfig::default()).reasons.is_empty());
        s.machine.network.dns.as_mut().unwrap().ok = false;
        assert_eq!(
            evaluate(&s, &LampConfig::default()).reasons[0].key,
            "net.internet"
        );
        s = was;
        s.machine.network.route = None;
        assert_eq!(
            evaluate(&s, &LampConfig::default()).reasons[0].key,
            "net.route"
        );
        // Before the first probe, a missing route is not news.
        s.machine.network.probed = false;
        assert!(evaluate(&s, &LampConfig::default())
            .reasons
            .iter()
            .all(|r| r.key != "net.route"));
    }

    /// Every field of `fixture` is in `out` with the same type, and the words
    /// of an enum (`level`) are the same words.
    pub(crate) fn covers(fixture: &serde_json::Value, out: &serde_json::Value, path: &str) {
        use serde_json::Value;
        match (fixture, out) {
            (Value::Object(f), Value::Object(o)) => {
                for (k, v) in f {
                    let next = format!("{path}.{k}");
                    let got = o.get(k).unwrap_or_else(|| panic!("{next} is gone"));
                    covers(v, got, &next);
                }
            }
            (Value::Array(f), Value::Array(o)) => {
                if let Some(f0) = f.first() {
                    let o0 = o.first().unwrap_or_else(|| panic!("{path} is empty"));
                    covers(f0, o0, &format!("{path}[0]"));
                }
            }
            (f, o) if path.ends_with(".level") => assert_eq!(f, o, "{path} changed its words"),
            (f, o) => assert_eq!(
                std::mem::discriminant(f),
                std::mem::discriminant(o),
                "{path} changed type"
            ),
        }
    }

    /// Every field and type in the checked-in lamp is still sent: other
    /// machines' daemons (`remote.hosts`) and scripts reading `rh status
    /// --json` read this shape, so it may only grow. Add to the fixture when a
    /// field is added; never remove one.
    #[test]
    fn the_lamp_contract_only_grows() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/lamp-contract.json")).unwrap();
        let mut s = Snapshot::default();
        s.disks.push(Disk {
            name: "nvme0n1".into(),
            filesystems: vec![fs("/data", 96, 4)],
            ..Default::default()
        });
        let mut lamp = evaluate(&s, &LampConfig::default());
        lamp.acked = lamp.reasons.clone();
        let out = serde_json::to_value(&lamp).unwrap();
        covers(&fixture, &out, "lamp");
    }

    #[test]
    fn other_machines_light_this_lamp() {
        let mut s = Snapshot::default();
        s.remotes.push(crate::model::RemoteHost {
            name: "rime".into(),
            online: true,
            ever: true,
            level: Level::Act,
            reasons: vec![
                Reason {
                    level: Level::Act,
                    text: "/mnt/tank is 96% full".into(),
                    tab: "storage".into(),
                    key: "fs:/mnt/tank".into(),
                    ..Default::default()
                },
                Reason {
                    level: Level::HeadsUp,
                    text: "from before keys".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::Act);
        assert_eq!(lamp.reasons[0].text, "rime: /mnt/tank is 96% full");
        assert_eq!(lamp.reasons[0].key, "remote:rime:fs:/mnt/tank");
        assert_eq!(lamp.reasons[1].key, "remote:rime:from before keys");
        s.remotes[0].online = false;
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.reasons[0].text, "rime is not answering");
        s.remotes[0].sleeps = true;
        assert_eq!(evaluate(&s, &LampConfig::default()).level, Level::Calm);
    }

    #[test]
    fn disk_ample_zero_disables_exemption_and_stale_local_disk_stays_lit() {
        let mut s = Snapshot::default();
        let mut small = fs("/small", 90_000_000, 10_000_000);
        small.stale = false;
        s.disks.push(Disk {
            name: "sda".into(),
            filesystems: vec![small],
            ..Default::default()
        });
        let t = LampConfig {
            disk_ample_gb: 0.0,
            ..Default::default()
        };
        let lamp = evaluate(&s, &t);
        assert_eq!(lamp.level, Level::HeadsUp);
        assert_eq!(lamp.reasons[0].key, "fs:/small");

        // Stale local disk with prior full size keeps Act AND raises fs.stale HeadsUp.
        let mut full_stale = fs("/full", 100, 0);
        full_stale.stale = true;
        full_stale.error = Some("Input/output error".into());
        s.disks[0].filesystems = vec![full_stale];
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::Act);
        assert!(lamp
            .reasons
            .iter()
            .any(|r| r.key == "fs:/full" && r.level == Level::Act));
        assert!(lamp
            .reasons
            .iter()
            .any(|r| r.key == "fs.stale:/full" && r.level == Level::HeadsUp));
    }

    #[test]
    fn duplicate_keys_keep_highest_severity_and_gpus_keep_distinct_keys() {
        let mut s = Snapshot::default();
        s.machine.gpus.push(crate::model::Gpu {
            id: "0000:01:00.0".into(),
            name: "RTX 3090".into(),
            temp: Some(85.0),
            ..Default::default()
        });
        s.machine.gpus.push(crate::model::Gpu {
            id: "0000:02:00.0".into(),
            name: "RTX 3090".into(),
            temp: Some(95.0),
            ..Default::default()
        });
        let lamp = evaluate(&s, &LampConfig::default());
        assert_eq!(lamp.level, Level::Act);
        assert_eq!(lamp.reasons.len(), 2);

        // Two remotes sharing the same key keep the worse level/rank.
        let mut r1 = crate::model::RemoteHost {
            name: "dup".into(),
            online: true,
            ever: true,
            level: Level::Act,
            reasons: vec![Reason {
                level: Level::Act,
                rank: 2,
                text: "/ is 99% full".into(),
                tab: "storage".into(),
                key: "fs:/".into(),
            }],
            ..Default::default()
        };
        let r2 = crate::model::RemoteHost {
            level: Level::HeadsUp,
            reasons: vec![Reason {
                level: Level::HeadsUp,
                rank: 0,
                text: "/ is 86% full".into(),
                tab: "storage".into(),
                key: "fs:/".into(),
            }],
            ..r1.clone()
        };
        r1.reasons.extend(r2.reasons.clone());
        let s2 = Snapshot {
            remotes: vec![r1, r2],
            ..Default::default()
        };
        let lamp2 = evaluate(&s2, &LampConfig::default());
        let fs_reason = lamp2
            .reasons
            .iter()
            .find(|r| r.key == "remote:dup:fs:/")
            .unwrap();
        assert_eq!(fs_reason.level, Level::Act);
        assert_eq!(fs_reason.rank, 2);
    }

    #[test]
    fn monotonic_envelope_ignores_wall_clock_step_backwards() {
        let t = LampConfig::default();
        let mut l = LampState::new();
        l.update_at(&at(1000.0, 88.0), &t, 0.0);
        assert_eq!(
            l.update_at(&at(1010.0, 88.0), &t, 10.0).level,
            Level::HeadsUp
        );
        // Condition clears and wall clock jumps back 1 hour, while monotonic advances.
        assert_eq!(l.update_at(&at(0.0, 60.0), &t, 15.0).level, Level::HeadsUp);
        assert_eq!(l.update_at(&at(35.0, 60.0), &t, 45.0).level, Level::Calm);
    }

    #[test]
    fn remote_auth_blind_stale_overdue_and_units_unwatched() {
        let mut s = Snapshot::default();
        s.machine.memory.total = 100;
        s.machine.health.units_unwatched = true;
        s.remotes = vec![
            crate::model::RemoteHost {
                name: "a".into(),
                auth_failed: true,
                ..Default::default()
            },
            crate::model::RemoteHost {
                name: "b".into(),
                online: true,
                blind: true,
                stale: true,
                ..Default::default()
            },
            crate::model::RemoteHost {
                name: "c".into(),
                overdue: true,
                ..Default::default()
            },
        ];
        let lamp = evaluate(&s, &LampConfig::default());
        assert!(!lamp.blind);
        assert!(lamp.unwatched.contains(&"units".to_string()));
        let keys: Vec<&str> = lamp.reasons.iter().map(|r| r.key.as_str()).collect();
        assert!(keys.contains(&"remote:a:auth"));
        assert!(keys.contains(&"remote:b:blind"));
        assert!(keys.contains(&"remote:b:stale"));
        assert!(keys.contains(&"remote:c"));
    }
}
