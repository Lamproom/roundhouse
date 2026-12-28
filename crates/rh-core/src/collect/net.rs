//! Network throughput across the physical interfaces, and the public IP.
//!
//! Throughput comes from `/sys/class/net/*/statistics`, summed over every
//! interface backed by a real device, so docker bridges, veths and loopback
//! never count and a renamed NIC needs no config.
//!
//! The public IP is opt-in (`network.public_ip`). It is fetched on a helper
//! thread with STUN, only while the drawer is open, at most
//! once a minute, so a sample never waits on the network.

use super::{push_hist, read, read_small};
use crate::model::{Link, Network};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const IP_EVERY: Duration = Duration::from_secs(60);
const IFACE_REFRESH: Duration = Duration::from_secs(60);

#[derive(Default)]
struct IpState {
    seen: super::stun::Seen,
    fetched: Option<Instant>,
    busy: bool,
}

/// One interface's counters on the last sample.
#[derive(Debug, Clone, Copy, Default)]
struct Counters {
    rx: u64,
    tx: u64,
    errors: u64,
    carrier: u64,
}

struct IfaceMeta {
    physical: bool,
    wireless: bool,
    tunnel_kind: Option<&'static str>,
}

#[derive(Default)]
struct LinkState {
    prev: Option<(Instant, Counters)>,
    best_speed: Option<u32>,
    /// When the link last had a speed, in wall time, which unlike `Instant`
    /// goes on while the machine sleeps.
    linked: Option<f64>,
    /// Error and flap increments with when they were seen.
    events: VecDeque<(Instant, u64, u64)>,
}

/// A link gone this long (unplugged, asleep) was moved: whatever it plugs
/// into next has its own best speed. A cable renegotiating takes seconds.
const MOVED_AFTER: f64 = 60.0;

impl LinkState {
    /// The link has speed `s` at `now` (Unix seconds).
    fn link(&mut self, s: u32, now: f64) {
        if self.linked.is_some_and(|t| now - t > MOVED_AFTER) {
            self.best_speed = None;
        }
        self.linked = Some(now);
        self.best_speed = Some(self.best_speed.map_or(s, |b| b.max(s)));
    }
}

#[derive(Default)]
pub struct NetReader {
    ifaces: HashMap<String, IfaceMeta>,
    ifaces_at: Option<Instant>,
    dev_file: super::ProcFile,
    dev_buf: Vec<u8>,
    links: HashMap<String, LinkState>,
    /// Tunnel byte counters on the last sample.
    tunnels: HashMap<String, (Instant, u64, u64)>,
    down: VecDeque<f32>,
    up: VecDeque<f32>,
    ip: Arc<Mutex<IpState>>,
}

/// Parsed row from `/proc/net/dev`.
struct DevStats {
    name: String,
    rx_bytes: u64,
    rx_errors: u64,
    tx_bytes: u64,
    tx_errors: u64,
}

fn parse_proc_net_dev(bytes: &[u8]) -> Vec<DevStats> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::with_capacity(8);
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let mut it = rest.split_whitespace();
        let rx_bytes = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let rx_errors = it.nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let tx_bytes = it.nth(5).and_then(|s| s.parse().ok()).unwrap_or(0);
        let tx_errors = it.nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        out.push(DevStats {
            name: name.trim().to_string(),
            rx_bytes,
            rx_errors,
            tx_bytes,
            tx_errors,
        });
    }
    out
}

fn classify_iface(root: &Path, name: &str) -> IfaceMeta {
    let dir = root.join(name);
    if dir.join("device").exists() {
        return IfaceMeta {
            physical: true,
            wireless: dir.join("wireless").exists(),
            tunnel_kind: None,
        };
    }
    let tunnel_kind = super::tunnel::classify_tunnel(&dir, name);
    IfaceMeta {
        physical: false,
        wireless: false,
        tunnel_kind,
    }
}

/// Interfaces backed by a device (`eno1`, `wlp8s0`), with their state.
pub fn physical(root: &Path) -> Vec<(String, bool)> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return vec![];
    };
    let mut buf = [0u8; 32];
    let mut out: Vec<(String, bool)> = rd
        .flatten()
        .filter(|e| e.path().join("device").exists())
        .map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let up =
                read_small(e.path().join("operstate"), &mut buf).is_some_and(|s| s.trim() == "up");
            (name, up)
        })
        .collect();
    out.sort();
    out
}

/// `/proc/net/wireless`: signal level in dBm by interface.
pub fn parse_wireless(text: &str) -> Vec<(String, f32)> {
    text.lines()
        .skip(2)
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            let level = rest.split_whitespace().nth(2)?;
            Some((
                name.trim().to_string(),
                level.trim_end_matches('.').parse().ok()?,
            ))
        })
        .collect()
}

/// How far a counter moved, or 0 when it went backwards (the interface was
/// replugged or reset).
fn delta(now: u64, prev: u64) -> u64 {
    now.saturating_sub(prev)
}

impl NetReader {
    fn refresh_ip(&self, servers: &[String]) {
        let mut st = self.ip.lock().unwrap();
        if st.busy || st.fetched.is_some_and(|t| t.elapsed() < IP_EVERY) {
            return;
        }
        st.busy = true;
        let servers = servers.to_vec();
        let shared = self.ip.clone();
        std::thread::spawn(move || {
            let seen = super::stun::discover(&servers);
            let mut st = shared.lock().unwrap();
            st.busy = false;
            st.fetched = Some(Instant::now());
            // Keep the last answer through a failed round.
            if seen.v4.is_some() || seen.v6.is_some() {
                st.seen = seen;
            }
        });
    }

    /// `open` controls STUN public-address probes (drawer open only); `deep`
    /// gates tunnel discovery and interface address enumeration. `stun` is the
    /// servers to ask for the public address, or empty when `network.public_ip`
    /// is off.
    pub fn sample(&mut self, open: bool, deep: bool, stun: &[String]) -> Network {
        let public_ip = !stun.is_empty();
        let root = Path::new("/sys/class/net");
        if self.ifaces_at.is_none_or(|t| t.elapsed() >= IFACE_REFRESH) {
            self.ifaces.clear();
            self.ifaces_at = Some(Instant::now());
        }
        let dev_ok = self.dev_file.read_into("/proc/net/dev", &mut self.dev_buf);
        let devs = if dev_ok {
            parse_proc_net_dev(&self.dev_buf)
        } else {
            vec![]
        };
        let mut any_wireless = false;
        let mut has_tunnel = false;
        for d in &devs {
            let meta = if let Some(m) = self.ifaces.get(d.name.as_str()) {
                m
            } else {
                let m = classify_iface(root, &d.name);
                self.ifaces.entry(d.name.clone()).or_insert(m)
            };
            any_wireless |= meta.physical && meta.wireless;
            has_tunnel |= meta.tunnel_kind.is_some();
        }
        self.ifaces.retain(|n, _| devs.iter().any(|d| d.name == *n));

        let wireless = if any_wireless {
            read("/proc/net/wireless")
                .map(|t| parse_wireless(&t))
                .unwrap_or_default()
        } else {
            vec![]
        };
        let now = Instant::now();
        let minute = Duration::from_secs(60);
        let mut links = Vec::new();
        let (mut down, mut up) = (0.0, 0.0);
        let mut have_rates = false;
        let mut small = [0u8; 32];
        let mut phys_names: Vec<&str> = Vec::new();
        let mut tun_devs: Vec<(&DevStats, &'static str)> = Vec::new();
        for d in &devs {
            let Some(meta) = self.ifaces.get(d.name.as_str()) else {
                continue;
            };
            if meta.physical {
                phys_names.push(&d.name);
                let dir = root.join(&d.name);
                let op = read_small(dir.join("operstate"), &mut small).map(str::trim);
                let is_up = op == Some("up");
                let speed_ok = !meta.wireless && matches!(op, Some("up" | "unknown"));
                let carrier = read_small(dir.join("carrier_changes"), &mut small)
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                // Only query `speed` on wired interfaces that are up or unknown.
                let speed = if speed_ok {
                    read_small(dir.join("speed"), &mut small)
                        .and_then(|v| v.trim().parse::<i64>().ok())
                        .filter(|s| *s > 0)
                        .map(|s| s as u32)
                } else {
                    None
                };
                let c = Counters {
                    rx: d.rx_bytes,
                    tx: d.tx_bytes,
                    errors: d.rx_errors + d.tx_errors,
                    carrier,
                };
                let st = if let Some(st) = self.links.get_mut(d.name.as_str()) {
                    st
                } else {
                    self.links.entry(d.name.clone()).or_default()
                };
                if let Some(s) = speed {
                    st.link(s, crate::now());
                }
                let (mut rd, mut wr) = (0.0, 0.0);
                if let Some((t, p)) = st.prev {
                    let dt = now.duration_since(t).as_secs_f64();
                    if dt > 0.0 {
                        rd = delta(c.rx, p.rx) as f64 / dt;
                        wr = delta(c.tx, p.tx) as f64 / dt;
                        have_rates = true;
                    }
                    let (e, f) = (delta(c.errors, p.errors), delta(c.carrier, p.carrier));
                    if e > 0 || f > 0 {
                        st.events.push_back((now, e, f));
                    }
                }
                while st
                    .events
                    .front()
                    .is_some_and(|(t, _, _)| now.duration_since(*t) > minute)
                {
                    st.events.pop_front();
                }
                st.prev = Some((now, c));
                down += rd;
                up += wr;
                links.push(Link {
                    name: d.name.clone(),
                    up: is_up,
                    speed,
                    best_speed: st.best_speed,
                    down: rd,
                    up_rate: wr,
                    errors_minute: st.events.iter().map(|e| e.1).sum(),
                    // A carrier change counts down and up separately.
                    flaps_minute: st.events.iter().map(|e| e.2).sum::<u64>() / 2,
                    signal_dbm: wireless.iter().find(|(n, _)| n == &d.name).map(|(_, s)| *s),
                    wireless: meta.wireless,
                });
            } else if deep {
                if let Some(kind) = meta.tunnel_kind {
                    tun_devs.push((d, kind));
                }
            }
        }
        links.sort_by(|a, b| a.name.cmp(&b.name));
        let mut tunnels = Vec::new();
        if deep && has_tunnel && !tun_devs.is_empty() {
            tun_devs.sort_by(|a, b| a.0.name.cmp(&b.0.name));
            let tun_names: Vec<&str> = tun_devs.iter().map(|(d, _)| d.name.as_str()).collect();
            let addrs = super::tunnel::addresses_for(&tun_names);
            let source = super::tunnel::source().map(|ip| ip.to_string());
            for (d, kind) in &tun_devs {
                let dir = root.join(&d.name);
                let flags = read_small(dir.join("flags"), &mut small)
                    .and_then(|f| u32::from_str_radix(f.trim().trim_start_matches("0x"), 16).ok())
                    .unwrap_or(0);
                let is_up = flags & 1 == 1
                    && read_small(dir.join("operstate"), &mut small)
                        .is_none_or(|s| s.trim() != "down");
                let (mut rd, mut wr) = (0.0, 0.0);
                if let Some((t, prx, ptx)) = self.tunnels.get_mut(d.name.as_str()) {
                    let dt = now.duration_since(*t).as_secs_f64();
                    if dt > 0.0 {
                        rd = delta(d.rx_bytes, *prx) as f64 / dt;
                        wr = delta(d.tx_bytes, *ptx) as f64 / dt;
                    }
                    *t = now;
                    *prx = d.rx_bytes;
                    *ptx = d.tx_bytes;
                } else {
                    self.tunnels
                        .insert(d.name.clone(), (now, d.rx_bytes, d.tx_bytes));
                }
                let addresses = addrs.get(d.name.as_str()).cloned().unwrap_or_default();
                let way_out = match (&source, addresses.is_empty()) {
                    (Some(src), false) => Some(addresses.iter().any(|a| a == src)),
                    _ => None,
                };
                tunnels.push(crate::model::Tunnel {
                    way_out,
                    addresses,
                    name: d.name.clone(),
                    kind: (*kind).to_string(),
                    up: is_up,
                    down: rd,
                    up_rate: wr,
                });
            }
            self.tunnels
                .retain(|n, _| tun_devs.iter().any(|(d, _)| d.name == *n));
        } else {
            self.tunnels.clear();
        }
        // Forget interfaces that went away, so a replug starts fresh.
        self.links.retain(|n, _| phys_names.iter().any(|i| *i == n));
        if have_rates {
            push_hist(&mut self.down, down.round() as f32);
            push_hist(&mut self.up, up.round() as f32);
        }
        if public_ip && open {
            self.refresh_ip(stun);
        }
        let seen = if public_ip {
            self.ip.lock().unwrap().seen.clone()
        } else {
            Default::default()
        };
        Network {
            interfaces: links
                .iter()
                .filter(|l| l.up)
                .map(|l| l.name.clone())
                .collect(),
            down,
            up,
            down_history: self.down.iter().copied().collect(),
            up_history: self.up.iter().copied().collect(),
            public_ip: seen.v4.map(|a| a.to_string()),
            public_ipv6: seen.v6.map(|a| a.to_string()),
            nat_keeps_port: seen.same_port,
            links,
            tunnels,
            ..Default::default()
        }
    }
}

/// Link speed the way it is sold: "2.5 Gb/s", "100 Mb/s".
pub fn speed(mbps: u32) -> String {
    if mbps >= 1000 {
        let g = mbps as f32 / 1000.0;
        if g.fract() == 0.0 {
            format!("{g:.0} Gb/s")
        } else {
            format!("{g:.1} Gb/s")
        }
    } else {
        format!("{mbps} Mb/s")
    }
}

/// A rate in bits per second, the way link speeds are given.
pub fn rate_bits(bps: f64) -> String {
    let b = bps * 8.0;
    if b < 1000.0 {
        format!("{b:.0} b/s")
    } else if b < 1_000_000.0 {
        format!("{:.0} kb/s", b / 1000.0)
    } else if b < 1_000_000_000.0 {
        format!("{:.1} Mb/s", b / 1_000_000.0)
    } else {
        format!("{:.2} Gb/s", b / 1_000_000_000.0)
    }
}

/// A rate in the units `network.units` asks for: "bytes" (the default) or
/// "bits".
pub fn rate_in(bps: f64, units: &str) -> String {
    if units == "bits" {
        rate_bits(bps)
    } else {
        rate(bps)
    }
}

/// Bytes per second in the units network tools use: 1000-based.
pub fn rate(bps: f64) -> String {
    if bps < 1000.0 {
        format!("{bps:.0} B/s")
    } else if bps < 1_000_000.0 {
        format!("{:.0} kB/s", bps / 1000.0)
    } else {
        format!("{:.1} MB/s", bps / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_link_has_a_new_best_speed() {
        let mut l = LinkState::default();
        l.link(2500, 0.0);
        // Renegotiated down within seconds: a cable.
        l.link(100, 10.0);
        assert_eq!(l.best_speed, Some(2500));
        // Unplugged over lunch, into a slower switch.
        l.link(1000, 1000.0);
        assert_eq!(l.best_speed, Some(1000));
    }

    #[test]
    fn rates() {
        assert_eq!(rate(512.0), "512 B/s");
        assert_eq!(rate(84_000.0), "84 kB/s");
        assert_eq!(rate(1_234_567.0), "1.2 MB/s");
    }

    #[test]
    fn only_real_devices() {
        let root = std::env::temp_dir().join(format!("rh-net-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("eno1/device")).unwrap();
        std::fs::write(root.join("eno1/operstate"), "up\n").unwrap();
        std::fs::create_dir_all(root.join("docker0")).unwrap();
        std::fs::create_dir_all(root.join("lo")).unwrap();
        assert_eq!(physical(&root), vec![("eno1".to_string(), true)]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wireless_signal() {
        // /proc/net/wireless with an associated Intel card.
        let text =
            "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE
 face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22
wlp8s0: 0000   54.  -56.  -256        0      0      0      0     21        0
";
        assert_eq!(parse_wireless(text), vec![("wlp8s0".to_string(), -56.0)]);
    }

    #[test]
    fn speeds_and_bits() {
        assert_eq!(speed(2500), "2.5 Gb/s");
        assert_eq!(speed(1000), "1 Gb/s");
        assert_eq!(speed(100), "100 Mb/s");
        assert_eq!(rate_bits(125_000.0), "1.0 Mb/s");
        assert_eq!(rate_in(84_000.0, "bytes"), "84 kB/s");
        assert_eq!(delta(5, 9), 0);
    }
}
