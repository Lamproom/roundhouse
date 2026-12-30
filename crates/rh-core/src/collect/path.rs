//! The way out: is the router there, is the internet there, does DNS work?
//! Three probes on a helper thread, so a sample never waits on the network.
//!
//! - The default route from `/proc/net/route` (and whether IPv6 has one).
//! - The gateway, with an ICMP echo on an unprivileged ping socket
//!   (`SOCK_DGRAM`/`IPPROTO_ICMP`, allowed by `net.ipv4.ping_group_range`).
//!   It never leaves the LAN, so it is always on.
//! - Opt-in (`network.internet_check`): an echo to an outside address and one
//!   DNS lookup through the system resolver, each with a deadline.
//!
//! A probe counts as failed after two misses in a row, so one lost packet
//! does not change the light.

use super::read;
use crate::model::{Reach, Route};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long one echo or lookup may take.
const DEADLINE: Duration = Duration::from_secs(2);
/// Between rounds while the drawer is open, and while it is closed.
const OPEN_EVERY: Duration = Duration::from_secs(10);
const CLOSED_EVERY: Duration = Duration::from_secs(30);

/// The IPv4 default route from `/proc/net/route`: interface and gateway, the
/// lowest metric first. A route with no gateway (PPP, some tunnels) goes
/// straight onto its link and has none.
pub fn parse_route(text: &str) -> Option<(String, Option<Ipv4Addr>)> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let iface = it.next()?;
            let dest = it.next()?;
            let gw = it.next()?;
            let flags = u32::from_str_radix(it.next()?, 16).ok()?;
            let metric: u32 = it.nth(2).and_then(|m| m.parse().ok()).unwrap_or(0);
            let mask = it.next().unwrap_or("00000000");
            // RTF_UP and not RTF_REJECT, to 0.0.0.0/0. A VPN's 0.0.0.0/1 is
            // not a default route.
            if dest != "00000000" || mask != "00000000" || flags & 0x1 == 0 || flags & 0x200 != 0 {
                return None;
            }
            let gw = u32::from_str_radix(gw, 16).ok()?;
            // RTF_GATEWAY.
            let gw = (flags & 0x2 != 0).then(|| Ipv4Addr::from(gw.swap_bytes()));
            Some((metric, iface.to_string(), gw))
        })
        .min_by_key(|(metric, _, _)| *metric)
        .map(|(_, iface, gw)| (iface, gw))
}

/// The IPv6 default route from `/proc/net/ipv6_route` (not the loopback
/// reject entries every kernel has): interface and gateway.
pub fn parse_route6(text: &str) -> Option<(String, Option<Ipv6Addr>)> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let dest = it.next()?;
            let prefix = it.next()?;
            let gw_s = it.nth(2)?;
            let metric_s = it.next()?;
            let flags_s = it.nth(2)?;
            let iface = it.next()?;
            if dest != "00000000000000000000000000000000" || prefix != "00" || iface == "lo" {
                return None;
            }
            let flags = u32::from_str_radix(flags_s, 16).ok()?;
            // RTF_UP, not RTF_REJECT.
            if flags & 0x1 == 0 || flags & 0x200 != 0 {
                return None;
            }
            let metric = u32::from_str_radix(metric_s, 16).ok()?;
            let gw = u128::from_str_radix(gw_s, 16)
                .ok()
                .filter(|g| *g != 0)
                .map(Ipv6Addr::from);
            Some((metric, iface.to_string(), gw))
        })
        .min_by_key(|(metric, _, _)| *metric)
        .map(|(_, iface, gw)| (iface, gw))
}

/// The way out, from both tables: IPv4's when there is one, else IPv6's.
pub fn route(
    v4: Option<(String, Option<Ipv4Addr>)>,
    v6: Option<(String, Option<Ipv6Addr>)>,
) -> Option<Route> {
    let ipv6 = v6.is_some();
    let words = |g: Option<String>| g.unwrap_or_default();
    match (v4, v6) {
        (Some((iface, gw)), _) => Some(Route {
            iface,
            gateway: words(gw.map(|g| g.to_string())),
            ipv4: true,
            ipv6,
        }),
        (None, Some((iface, gw))) => Some(Route {
            iface,
            gateway: words(gw.map(|g| g.to_string())),
            ipv4: false,
            ipv6,
        }),
        (None, None) => None,
    }
}

/// Sends one ICMP echo on an unprivileged ping socket and returns the round
/// trip in milliseconds.
#[cfg(target_os = "linux")]
pub fn ping(addr: IpAddr) -> Option<f32> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let (domain, proto, echo) = match addr {
        IpAddr::V4(_) => (libc::AF_INET, libc::IPPROTO_ICMP, 8u8),
        IpAddr::V6(_) => (libc::AF_INET6, libc::IPPROTO_ICMPV6, 128u8),
    };
    // SAFETY: socket() has no preconditions; the fd is owned below.
    let fd = unsafe { libc::socket(domain, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, proto) };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is a fresh descriptor nobody else owns.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    let tv = libc::timeval {
        tv_sec: DEADLINE.as_secs() as libc::time_t,
        tv_usec: 0,
    };
    // SAFETY: tv outlives the call and the size is right.
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    // Type, code, checksum and id are filled by the kernel for ping sockets
    // except the type; the sequence number lets us match the reply.
    let seq: u16 =
        (std::process::id() as u16).wrapping_add(Instant::now().elapsed().subsec_nanos() as u16);
    let mut pkt = [0u8; 16];
    pkt[0] = echo;
    pkt[6..8].copy_from_slice(&seq.to_be_bytes());
    let (sa, len) = sockaddr(addr);
    let start = Instant::now();
    // SAFETY: pkt and sa are valid for the lengths given.
    let sent = unsafe {
        libc::sendto(
            sock.as_raw_fd(),
            pkt.as_ptr() as *const libc::c_void,
            pkt.len(),
            0,
            &sa as *const _ as *const libc::sockaddr,
            len,
        )
    };
    if sent < 0 {
        return None;
    }
    let mut buf = [0u8; 128];
    while let Some(left) = DEADLINE.checked_sub(start.elapsed()) {
        if left.is_zero() {
            break;
        }
        let tv = libc::timeval {
            tv_sec: left.as_secs() as libc::time_t,
            tv_usec: if left.as_secs() == 0 {
                left.subsec_micros().max(1000) as libc::suseconds_t
            } else {
                left.subsec_micros() as libc::suseconds_t
            },
        };
        // SAFETY: tv outlives the call and the size is right.
        unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                &tv as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
        }
        // SAFETY: buf is valid for its length.
        let n = unsafe {
            libc::recv(
                sock.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
            )
        };
        if n < 8 {
            return None;
        }
        // An echo reply (0, or 129 for ICMPv6) with our sequence number.
        let reply = if echo == 8 { 0 } else { 129 };
        if buf[0] == reply && buf[6..8] == seq.to_be_bytes() {
            return Some(start.elapsed().as_secs_f32() * 1000.0);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn sockaddr(addr: IpAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: an all-zero sockaddr_storage is a valid value.
    let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let len = match addr {
        IpAddr::V4(a) => {
            // SAFETY: sockaddr_storage is large enough and aligned for sockaddr_in.
            let sin = unsafe { &mut *(&mut ss as *mut _ as *mut libc::sockaddr_in) };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_addr.s_addr = u32::from_ne_bytes(a.octets());
            std::mem::size_of::<libc::sockaddr_in>()
        }
        IpAddr::V6(a) => {
            // SAFETY: as above, for sockaddr_in6.
            let sin6 = unsafe { &mut *(&mut ss as *mut _ as *mut libc::sockaddr_in6) };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_addr.s6_addr = a.octets();
            std::mem::size_of::<libc::sockaddr_in6>()
        }
    };
    (ss, len as libc::socklen_t)
}

#[cfg(not(target_os = "linux"))]
pub fn ping(_addr: IpAddr) -> Option<f32> {
    None
}

/// Resolves a name through the system resolver, on its own thread so a hung
/// resolver costs the deadline and no more. The address and how long it took
/// in milliseconds.
pub fn lookup(name: &str) -> Option<(IpAddr, f32)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let name = format!("{name}:443");
    let start = Instant::now();
    std::thread::spawn(move || {
        let at = name.to_socket_addrs().ok().and_then(|mut a| a.next());
        let _ = tx.send(at);
    });
    let at = rx.recv_timeout(DEADLINE).ok()??;
    Some((at.ip(), start.elapsed().as_secs_f32() * 1000.0))
}

/// What the probe thread knows, shared with the sampler.
#[derive(Debug, Default)]
struct Known {
    /// The route is known: found, or missed twice in a row. One miss at login
    /// only means the network is still coming up.
    done: bool,
    route: Option<Route>,
    route_misses: u32,
    gateway: Option<Reach>,
    internet: Option<Reach>,
    dns: Option<Reach>,
    tailscale: Option<crate::model::Tailscale>,
}

/// Folds the default route across probes: losing a route counts only after two
/// misses in a row so a DHCP renewal does not chatter.
pub fn fold_route(prev: Option<&Route>, misses: &mut u32, cur: Option<Route>) -> Option<Route> {
    match cur {
        Some(r) => {
            *misses = 0;
            Some(r)
        }
        None => {
            *misses = misses.saturating_add(1);
            if *misses < 2 {
                prev.cloned()
            } else {
                None
            }
        }
    }
}

/// Folds one attempt into a probe's state: it fails only after two misses
/// in a row.
pub fn fold(prev: Option<&Reach>, target: &str, ms: Option<f32>) -> Reach {
    // Another target (the café's router after home's) has its own record.
    let prev = prev.filter(|p| p.target == target);
    let misses = match ms {
        Some(_) => 0,
        None => prev.map_or(0, |p| p.misses) + 1,
    };
    Reach {
        target: target.to_string(),
        ok: misses < 2,
        ms: ms.or_else(|| prev.and_then(|p| p.ms).filter(|_| misses < 2)),
        misses,
        ever: ms.is_some() || prev.is_some_and(|p| p.ever),
    }
}

/// What to probe, from the config.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// Probe outside the LAN at all.
    pub internet: bool,
    pub host: String,
    pub name: String,
}

pub struct Prober {
    known: Arc<Mutex<Known>>,
    deep: Arc<(Mutex<bool>, Condvar)>,
    plan: Arc<Mutex<Plan>>,
    last_deep: bool,
    last_plan: Plan,
    started: bool,
}

impl Default for Prober {
    fn default() -> Self {
        Prober {
            known: Arc::new(Mutex::new(Known::default())),
            deep: Arc::new((Mutex::new(false), Condvar::new())),
            plan: Arc::new(Mutex::new(Plan::default())),
            last_deep: false,
            last_plan: Plan::default(),
            started: false,
        }
    }
}

impl Prober {
    /// The latest route and probe results. Starts the probe thread the first
    /// time.
    #[allow(clippy::type_complexity)]
    pub fn sample(
        &mut self,
        deep: bool,
        internet: bool,
        host: &str,
        name: &str,
    ) -> (
        bool,
        Option<Route>,
        [Option<Reach>; 3],
        Option<crate::model::Tailscale>,
    ) {
        if self.last_deep != deep {
            self.last_deep = deep;
            let (lock, cv) = &*self.deep;
            let mut cur = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *cur != deep {
                *cur = deep;
                cv.notify_all();
            }
        }
        if self.last_plan.internet != internet
            || self.last_plan.host != host
            || self.last_plan.name != name
        {
            self.last_plan.internet = internet;
            self.last_plan.host.clear();
            self.last_plan.host.push_str(host);
            self.last_plan.name.clear();
            self.last_plan.name.push_str(name);
            *self.plan.lock().unwrap() = self.last_plan.clone();
        }
        if !self.started {
            self.started = true;
            let (k, d, p) = (self.known.clone(), self.deep.clone(), self.plan.clone());
            std::thread::spawn(move || probe_loop(k, d, p));
        }
        let k = self.known.lock().unwrap();
        (
            k.done,
            k.route.clone(),
            [k.gateway.clone(), k.internet.clone(), k.dns.clone()],
            k.tailscale.clone(),
        )
    }
}

fn probe_loop(known: Arc<Mutex<Known>>, deep: Arc<(Mutex<bool>, Condvar)>, plan: Arc<Mutex<Plan>>) {
    let mut last_deep = false;
    // The last address `probe_host` resolved to, so DNS failing does not read
    // as the internet failing.
    let mut host_at: Option<(String, IpAddr)> = None;
    loop {
        let start = Instant::now();
        let plan_now = plan.lock().unwrap().clone();
        let v4_raw = read("/proc/net/route");
        let v6_raw = read("/proc/net/ipv6_route");
        let routes_read = v4_raw.is_some() || v6_raw.is_some();
        let v4 = v4_raw.as_deref().and_then(parse_route);
        let v6 = v6_raw.as_deref().and_then(parse_route6);
        // A link-local IPv6 router needs its interface to be pinged; it is
        // left unasked.
        let gw = match (&v4, &v6) {
            (Some((_, g)), _) => g.map(IpAddr::V4),
            (None, Some((_, g))) => g.filter(|g| !g.is_unicast_link_local()).map(IpAddr::V6),
            (None, None) => None,
        };
        let gw_ms = gw.and_then(ping);
        let outside = plan_now.internet.then(|| {
            let host = match plan_now.host.parse::<IpAddr>() {
                Ok(ip) => Some(ip),
                Err(_) => {
                    if let Some((ip, _)) = lookup(&plan_now.host) {
                        host_at = Some((plan_now.host.clone(), ip));
                    }
                    host_at
                        .as_ref()
                        .filter(|(name, _)| *name == plan_now.host)
                        .map(|(_, ip)| *ip)
                }
            };
            (
                host.and_then(ping),
                lookup(&plan_now.name).map(|(_, ms)| ms),
            )
        });
        let tailscale = super::tunnel::tailscale();
        {
            let mut k = known.lock().unwrap();
            if routes_read {
                let prev_route = k.route.take();
                let mut misses = k.route_misses;
                k.route = fold_route(prev_route.as_ref(), &mut misses, route(v4, v6));
                k.route_misses = misses;
                k.done |= k.route.is_some() || misses >= 2;
                k.gateway = gw.map(|g| fold(k.gateway.as_ref(), &g.to_string(), gw_ms));
            }
            k.tailscale = tailscale;
            match outside {
                Some((inet, dns)) => {
                    k.internet = Some(fold(k.internet.as_ref(), &plan_now.host, inet));
                    k.dns = Some(fold(k.dns.as_ref(), &plan_now.name, dns));
                }
                None => {
                    k.internet = None;
                    k.dns = None;
                }
            }
        }
        // Sleep until the next round; opening the drawer wakes and starts one sooner.
        let (lock, cv) = &*deep;
        let mut d = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let cur = *d;
            let every = if cur { OPEN_EVERY } else { CLOSED_EVERY };
            if (cur && !last_deep) || start.elapsed() >= every {
                last_deep = cur;
                break;
            }
            last_deep = cur;
            let Some(left) = every.checked_sub(start.elapsed()) else {
                break;
            };
            if left.is_zero() {
                break;
            }
            d = cv
                .wait_timeout_while(d, left, |v| *v == cur)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // From a desktop on a UniFi LAN with Docker installed.
    const ROUTE: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eno1\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
eno1\t0942E19C\t0101A8C0\t0007\t0\t0\t0\tFFFFFFFF\t0\t0\t0
docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
eno1\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
";

    // No IPv6 default route: only the loopback reject entries.
    const ROUTE6: &str = "fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001     eno1
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo
";

    #[test]
    fn default_routes() {
        assert_eq!(
            parse_route(ROUTE),
            Some(("eno1".to_string(), Some(Ipv4Addr::new(192, 168, 1, 1))))
        );
        assert_eq!(parse_route("Iface\tDestination\n"), None);
        assert_eq!(parse_route6(ROUTE6), None);
        let with = format!("{ROUTE6}00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00450003     eno1\n");
        assert_eq!(
            parse_route6(&with),
            Some((
                "eno1".to_string(),
                Some("fe80::1".parse::<Ipv6Addr>().unwrap())
            ))
        );
    }

    // `ip route add default dev ppp0`, and a VPN's 0.0.0.0/1 beside a Wi-Fi
    // default route with a worse metric than the wired one.
    const ONLINK: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
ppp0\t00000000\t00000000\t0001\t0\t0\t0\t00000000\t0\t0\t0
";
    const MANY: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
wg0\t00000000\t00000000\t0001\t0\t0\t0\t00000080\t0\t0\t0
wlan0\t00000000\t0102A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
eno1\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
";

    #[test]
    fn routes_without_a_gateway_or_without_ipv4_are_still_a_way_out() {
        assert_eq!(parse_route(ONLINK), Some(("ppp0".to_string(), None)));
        assert_eq!(
            parse_route(MANY),
            Some(("eno1".to_string(), Some(Ipv4Addr::new(192, 168, 1, 1))))
        );
        let r = route(parse_route(ONLINK), None).unwrap();
        assert_eq!((r.gateway.as_str(), r.ipv4, r.ipv6), ("", true, false));
        let only6 = route(
            None,
            Some(("eno1".into(), Some("fe80::1".parse().unwrap()))),
        )
        .unwrap();
        assert_eq!(
            (only6.gateway.as_str(), only6.ipv4, only6.ipv6),
            ("fe80::1", false, true)
        );
        assert_eq!(route(None, None), None);
    }

    #[test]
    fn another_target_starts_over() {
        let home = fold(None, "192.168.1.1", Some(0.4));
        let cafe = fold(Some(&home), "10.0.0.1", None);
        assert!(!cafe.ever && cafe.misses == 1);
    }

    #[test]
    fn one_miss_is_not_a_failure() {
        let a = fold(None, "192.168.1.1", Some(0.4));
        assert!(a.ok);
        let b = fold(Some(&a), "192.168.1.1", None);
        assert!(b.ok && b.misses == 1);
        let c = fold(Some(&b), "192.168.1.1", None);
        assert!(!c.ok && c.ms.is_none());
        assert_eq!(c.misses, 2);
        assert!(fold(Some(&c), "192.168.1.1", Some(0.5)).ok);
    }

    #[test]
    fn route_uses_two_miss_rule() {
        let r = Route {
            iface: "eno1".into(),
            gateway: "192.168.1.1".into(),
            ipv4: true,
            ipv6: false,
        };
        let mut misses = 0;
        let kept = fold_route(Some(&r), &mut misses, None);
        assert_eq!(kept.as_ref(), Some(&r));
        assert_eq!(misses, 1);
        let lost = fold_route(kept.as_ref(), &mut misses, None);
        assert_eq!(lost, None);
        assert_eq!(misses, 2);
        let back = fold_route(lost.as_ref(), &mut misses, Some(r.clone()));
        assert_eq!(back.as_ref(), Some(&r));
        assert_eq!(misses, 0);
    }
}
