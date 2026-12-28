//! VPNs and tunnels. The throughput counter leaves them out on purpose
//! (their traffic also crosses the real NIC), but whether the VPN is up is
//! worth seeing: WireGuard and tun interfaces from `/sys/class/net`, their
//! addresses from `getifaddrs`, and Tailscale's own view from its local API
//! socket when Tailscale runs.

use super::{read, read_small, read_trim};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;

pub(crate) fn classify_tunnel(dir: &Path, name: &str) -> Option<&'static str> {
    let uevent = read(dir.join("uevent")).unwrap_or_default();
    let devtype = uevent
        .lines()
        .find_map(|l| l.strip_prefix("DEVTYPE="))
        .unwrap_or("");
    if devtype == "wireguard" {
        Some("WireGuard")
    } else if dir.join("tun_flags").exists() {
        if name.starts_with("tailscale") {
            Some("Tailscale")
        } else {
            Some("tun")
        }
    } else {
        let mut buf = [0u8; 16];
        if read_small(dir.join("type"), &mut buf).is_some_and(|s| s.trim() == "512") {
            Some("PPP")
        } else {
            None
        }
    }
}

/// One tunnel interface: (name, kind, up).
pub fn find(root: &Path) -> Vec<(String, String, bool)> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return vec![];
    };
    let mut out: Vec<(String, String, bool)> = rd
        .flatten()
        .filter(|e| !e.path().join("device").exists())
        .filter_map(|e| {
            let dir = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let kind = classify_tunnel(&dir, &name)?;
            // IFF_UP in the flags, and not reported down.
            let flags = read_trim(dir.join("flags"))
                .and_then(|f| u32::from_str_radix(f.trim_start_matches("0x"), 16).ok())
                .unwrap_or(0);
            let up = flags & 1 == 1 && read_trim(dir.join("operstate")).as_deref() != Some("down");
            Some((name, kind.to_string(), up))
        })
        .collect();
    out.sort();
    out
}

/// Every interface's addresses, by name.
#[cfg(unix)]
pub fn addresses() -> HashMap<String, Vec<String>> {
    addresses_impl(None)
}

#[cfg(unix)]
pub(crate) fn addresses_for(only: &[&str]) -> HashMap<String, Vec<String>> {
    addresses_impl(Some(only))
}

#[cfg(unix)]
fn addresses_impl(only: Option<&[&str]>) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list we free below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a node of the list getifaddrs returned.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        // SAFETY: ifa_name is a NUL-terminated string owned by the list.
        let name_c = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) };
        let name_s = name_c.to_string_lossy();
        if let Some(filter) = only {
            if !filter.iter().any(|n| *n == name_s.as_ref()) {
                continue;
            }
        }
        // SAFETY: ifa_addr is non-null and its family says which struct it is.
        let addr = unsafe {
            match i32::from((*ifa.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    Some(std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)).to_string())
                }
                libc::AF_INET6 => {
                    let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    let a = std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                    // Link-local addresses say nothing about the tunnel.
                    (a.segments()[0] & 0xffc0 != 0xfe80).then(|| a.to_string())
                }
                _ => None,
            }
        };
        if let Some(a) = addr {
            if let Some(v) = out.get_mut(name_s.as_ref()) {
                v.push(a);
            } else {
                out.insert(name_s.into_owned(), vec![a]);
            }
        }
    }
    // SAFETY: head came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(not(unix))]
pub fn addresses() -> HashMap<String, Vec<String>> {
    HashMap::new()
}

#[cfg(not(unix))]
pub(crate) fn addresses_for(_only: &[&str]) -> HashMap<String, Vec<String>> {
    HashMap::new()
}

/// The address internet traffic leaves from: the kernel's own route choice,
/// which a split default (`0.0.0.0/1`) and WireGuard's policy routing both
/// steer and `/proc/net/route` does not show. Connecting a UDP socket sends
/// nothing; the targets are documentation addresses no VPN has behind it.
pub fn source() -> Option<IpAddr> {
    let from = |bind: &str, to: &str| {
        let s = std::net::UdpSocket::bind(bind).ok()?;
        s.connect(to).ok()?;
        Some(s.local_addr().ok()?.ip())
    };
    from("0.0.0.0:0", "203.0.113.1:9").or_else(|| from("[::]:0", "[2001:db8::1]:9"))
}

/// Whether a tunnel with these addresses is the way out, given `source`.
pub fn way_out(addresses: &[String], source: Option<IpAddr>) -> Option<bool> {
    let source = source?.to_string();
    (!addresses.is_empty()).then(|| addresses.contains(&source))
}

/// Tailscale's state from its local API reply to `GET /localapi/v0/status`.
pub fn parse_tailscale(body: &str) -> Option<crate::model::Tailscale> {
    use serde::de::{IgnoredAny, MapAccess, Visitor};
    use serde::{Deserialize, Deserializer};
    #[derive(Default)]
    struct PeerCounts {
        total: usize,
        online: usize,
    }
    impl<'de> Deserialize<'de> for PeerCounts {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = PeerCounts;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a Peer map")
                }
                fn visit_unit<E>(self) -> Result<PeerCounts, E> {
                    Ok(PeerCounts::default())
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PeerCounts, A::Error> {
                    let mut c = PeerCounts::default();
                    while map.next_key::<IgnoredAny>()?.is_some() {
                        let node: RawNode = map.next_value()?;
                        c.total += 1;
                        if node.online {
                            c.online += 1;
                        }
                    }
                    Ok(c)
                }
            }
            d.deserialize_any(V)
        }
    }
    #[derive(Deserialize, Default)]
    struct RawNode {
        #[serde(rename = "Online", default)]
        online: bool,
    }
    #[derive(Deserialize)]
    struct RawStatus {
        #[serde(rename = "BackendState")]
        backend_state: String,
        #[serde(rename = "Self", default)]
        self_node: Option<RawNode>,
        #[serde(rename = "TailscaleIPs", default)]
        ips: Option<Vec<String>>,
        #[serde(rename = "Peer", default)]
        peers: PeerCounts,
    }
    let s: RawStatus = serde_json::from_str(body).ok()?;
    Some(crate::model::Tailscale {
        state: s.backend_state,
        online: s.self_node.is_some_and(|n| n.online),
        ips: s.ips.unwrap_or_default(),
        peers: s.peers.total,
        peers_online: s.peers.online,
    })
}

/// Asks tailscaled over its socket, when it runs. Called from a helper
/// thread; the socket gets a 2 s deadline.
#[cfg(unix)]
pub fn tailscale() -> Option<crate::model::Tailscale> {
    use std::io::{Read, Write};
    let path = [
        "/run/tailscale/tailscaled.sock",
        "/var/run/tailscale/tailscaled.sock",
    ]
    .into_iter()
    .find(|p| Path::new(p).exists())?;
    let mut s = std::os::unix::net::UnixStream::connect(path).ok()?;
    let t = Some(std::time::Duration::from_secs(2));
    s.set_read_timeout(t).ok()?;
    s.set_write_timeout(t).ok()?;
    s.write_all(
        b"GET /localapi/v0/status?peers=true HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\r\n",
    )
    .ok()?;
    let mut buf = String::new();
    s.take(4 << 20).read_to_string(&mut buf).ok()?;
    let (head, body) = buf.split_once("\r\n\r\n")?;
    head.starts_with("HTTP/1.").then_some(())?;
    head.split_whitespace().nth(1).filter(|c| *c == "200")?;
    parse_tailscale(body)
}

#[cfg(not(unix))]
pub fn tailscale() -> Option<crate::model::Tailscale> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, files: &[(&str, &str)]) {
        std::fs::create_dir_all(dir).unwrap();
        for (f, v) in files {
            std::fs::write(dir.join(f), format!("{v}\n")).unwrap();
        }
    }

    #[test]
    fn finds_tunnels_not_bridges() {
        let root = std::env::temp_dir().join(format!("rh-tun-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // What the kernel shows for each kind.
        write(
            &root.join("wg0"),
            &[
                ("uevent", "DEVTYPE=wireguard\nINTERFACE=wg0"),
                ("flags", "0x91"),
                ("operstate", "unknown"),
                ("type", "65534"),
            ],
        );
        write(
            &root.join("tailscale0"),
            &[
                ("uevent", "INTERFACE=tailscale0"),
                ("tun_flags", "0x1002"),
                ("flags", "0x11"),
                ("operstate", "unknown"),
                ("type", "65534"),
            ],
        );
        write(
            &root.join("docker0"),
            &[
                ("uevent", "DEVTYPE=bridge\nINTERFACE=docker0"),
                ("flags", "0x1003"),
                ("operstate", "down"),
                ("type", "1"),
            ],
        );
        write(
            &root.join("lo"),
            &[
                ("uevent", "INTERFACE=lo"),
                ("flags", "0x9"),
                ("operstate", "unknown"),
                ("type", "772"),
            ],
        );
        assert_eq!(
            find(&root),
            vec![
                ("tailscale0".to_string(), "Tailscale".to_string(), true),
                ("wg0".to_string(), "WireGuard".to_string(), true),
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_split_tunnel_is_not_the_way_out() {
        // OpenVPN beside a wired LAN, as `ip addr` showed them.
        let tun0 = ["100.96.8.124".to_string(), "fd:0:0:8120::40".to_string()];
        let via = |ip: &str| way_out(&tun0, Some(ip.parse().unwrap()));
        assert_eq!(via("192.168.1.55"), Some(false));
        assert_eq!(via("100.96.8.124"), Some(true));
        // No route out, or no address to compare: nobody knows.
        assert_eq!(way_out(&tun0, None), None);
        assert_eq!(way_out(&[], Some("192.168.1.55".parse().unwrap())), None);

        let mut t = crate::model::Tunnel {
            kind: "tun".into(),
            up: true,
            addresses: tun0.to_vec(),
            way_out: Some(false),
            ..Default::default()
        };
        assert_eq!(t.text(), "VPN for its own networks only · 100.96.8.124");
        t.way_out = Some(true);
        assert_eq!(t.text(), "VPN, the way out · 100.96.8.124");
        t.up = false;
        assert_eq!(t.text(), "VPN · 100.96.8.124");
        t.addresses.clear();
        assert_eq!(t.text(), "tun");
    }

    #[test]
    fn reads_tailscale_status() {
        // Trimmed from a tailscaled 1.7x status reply.
        let body = r#"{"Version":"1.76.6","BackendState":"Running","TailscaleIPs":["100.101.102.103","fd7a:115c:a1e0::1"],
            "Self":{"HostName":"desk","Online":true},
            "Peer":{"nodekey:a":{"HostName":"nas","Online":true},"nodekey:b":{"HostName":"phone","Online":false}}}"#;
        let t = parse_tailscale(body).unwrap();
        assert_eq!(t.state, "Running");
        assert!(t.online);
        assert_eq!(t.ips[0], "100.101.102.103");
        assert_eq!((t.peers, t.peers_online), (2, 1));
        assert!(parse_tailscale(r#"{"BackendState":"NeedsLogin"}"#).is_some_and(|t| !t.online));
        let nil_ips = parse_tailscale(
            r#"{"BackendState":"NeedsLogin","TailscaleIPs":null,"Self":{"Online":false}}"#,
        )
        .unwrap();
        assert_eq!(nil_ips.state, "NeedsLogin");
        assert!(nil_ips.ips.is_empty());
    }
}
