//! Network traffic by app, and who each app talks to.
//!
//! The kernel's socket diagnostics (netlink `NETLINK_SOCK_DIAG`, what `ss`
//! reads) list every TCP connection with its `tcp_info`, which counts the
//! bytes it has received and the bytes the peer has acknowledged. No
//! privilege is needed. A socket's inode leads to the process holding it
//! through `/proc/*/fd`, and the process to its app through its cgroup, the
//! way memory by app counts.
//!
//! What it cannot see: UDP carries no byte counts, so QUIC (much of a
//! browser's traffic) shows its peers but no traffic; a connection that
//! opens and closes between two samples; and which app holds a socket that
//! belongs to another user's process.

use super::apps;
use crate::model::{NetApp, Peer};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::time::{Duration, Instant};

/// One socket from a sock_diag dump.
#[derive(Debug, Clone, PartialEq)]
pub struct Conn {
    /// `tcp` or `udp`.
    pub proto: &'static str,
    pub remote: IpAddr,
    pub port: u16,
    pub uid: u32,
    /// 0 for a socket no process holds any more (closing).
    pub inode: u64,
    /// The kernel's id for the socket, unique for as long as it lives.
    pub cookie: u64,
    /// Bytes the peer acknowledged and bytes received (TCP only).
    pub bytes: Option<(u64, u64)>,
}

const SOCK_DIAG_BY_FAMILY: u16 = 20;
#[cfg(target_os = "linux")]
const TCPDIAG_GETSOCK: u16 = 18;
#[cfg(target_os = "linux")]
const TCP_LISTEN: u8 = 10;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const INET_DIAG_INFO: u16 = 2;
/// `struct nlmsghdr`.
const HDR: usize = 16;
/// `struct inet_diag_msg`.
const MSG: usize = 72;
/// `AF_INET` and `AF_INET6` as the kernel writes them.
const INET: u8 = 2;
const INET6: u8 = 10;
/// Where `tcpi_bytes_acked` and `tcpi_bytes_received` sit in `struct
/// tcp_info` (Linux 4.1 and later).
const BYTES_ACKED: usize = 120;
const BYTES_RECEIVED: usize = 128;

/// TCP states worth listing: established and the ones either side of it.
/// Listeners are the Ports tab's; TIME_WAIT sockets carry no counters.
#[cfg(target_os = "linux")]
const TCP_STATES: u32 = 1 << 1 | 1 << 2 | 1 << 4 | 1 << 5 | 1 << 8 | 1 << 9 | 1 << 11;
/// A UDP socket "established" is one connected to a peer (a QUIC client).
#[cfg(target_os = "linux")]
const UDP_STATES: u32 = 1 << 1;

fn align(n: usize) -> usize {
    (n + 3) & !3
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// An address from an inet_diag socket id. An IPv4-mapped IPv6 address (a
/// dual-stack socket talking IPv4) reads as IPv4.
fn addr(family: u8, raw: &[u8]) -> Option<IpAddr> {
    match family {
        INET => Some(IpAddr::V4(Ipv4Addr::from(
            <[u8; 4]>::try_from(raw.get(..4)?).ok()?,
        ))),
        INET6 => {
            let a = Ipv6Addr::from(<[u8; 16]>::try_from(raw.get(..16)?).ok()?);
            Some(a.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(a)))
        }
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn raw_addr(family: u8, raw: &[u8]) -> Option<IpAddr> {
    match family {
        INET => Some(IpAddr::V4(Ipv4Addr::from(
            <[u8; 4]>::try_from(raw.get(..4)?).ok()?,
        ))),
        INET6 => Some(IpAddr::V6(Ipv6Addr::from(
            <[u8; 16]>::try_from(raw.get(..16)?).ok()?,
        ))),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn listen_socket(m: &[u8]) -> Option<super::ports::Socket> {
    if m.len() < MSG {
        return None;
    }
    Some(super::ports::Socket {
        addr: raw_addr(m[0], &m[8..24])?,
        port: u16::from_be_bytes([m[4], m[5]]),
        uid: u32_at(m, 64)?,
        inode: u32_at(m, 68)? as u64,
    })
}

/// One `inet_diag_msg` and its attributes.
fn conn(m: &[u8], proto: &'static str) -> Option<Conn> {
    if m.len() < MSG {
        return None;
    }
    let remote = addr(m[0], &m[24..40])?;
    let mut bytes = None;
    let mut a = MSG;
    while a + 4 <= m.len() {
        let len = u16_at(m, a)? as usize;
        if len < 4 || a + len > m.len() {
            break;
        }
        if u16_at(m, a + 2)? & 0x3fff == INET_DIAG_INFO {
            let info = &m[a + 4..a + len];
            if let (Some(up), Some(down)) =
                (u64_at(info, BYTES_ACKED), u64_at(info, BYTES_RECEIVED))
            {
                bytes = Some((up, down));
            }
        }
        a += align(len);
    }
    Some(Conn {
        proto,
        remote,
        port: u16::from_be_bytes([m[6], m[7]]),
        uid: u32_at(m, 64)?,
        inode: u32_at(m, 68)? as u64,
        cookie: u32_at(m, 44)? as u64 | (u32_at(m, 48)? as u64) << 32,
        bytes,
    })
}

#[cfg(target_os = "linux")]
const NLM_F_DUMP_INTR: u16 = libc::NLM_F_DUMP_INTR as u16;
#[cfg(not(target_os = "linux"))]
const NLM_F_DUMP_INTR: u16 = 0x10;

/// Outcome of parsing one netlink sock_diag datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseStatus {
    More,
    Done,
    Invalid,
}

/// Reads the sockets out of one buffer of a sock_diag reply into `out`.
/// Returns `Invalid` on malformed headers/lengths, `NLMSG_ERROR`, sequence
/// mismatches, or `NLM_F_DUMP_INTR` so callers discard and reopen the socket.
pub fn parse(
    buf: &[u8],
    proto: &'static str,
    expected_seq: u32,
    out: &mut Vec<Conn>,
) -> ParseStatus {
    let mut off = 0;
    while off < buf.len() {
        let Some(hdr_end) = off.checked_add(HDR).filter(|&e| e <= buf.len()) else {
            return ParseStatus::Invalid;
        };
        let (Some(len), Some(kind), Some(flags), Some(seq)) = (
            u32_at(buf, off),
            u16_at(buf, off + 4),
            u16_at(buf, off + 6),
            u32_at(buf, off + 8),
        ) else {
            return ParseStatus::Invalid;
        };
        let len = len as usize;
        if len < HDR {
            return ParseStatus::Invalid;
        }
        let Some(msg_end) = off.checked_add(len).filter(|&e| e <= buf.len()) else {
            return ParseStatus::Invalid;
        };
        if seq != expected_seq || flags & NLM_F_DUMP_INTR != 0 {
            return ParseStatus::Invalid;
        }
        match kind {
            NLMSG_DONE => return ParseStatus::Done,
            NLMSG_ERROR => return ParseStatus::Invalid,
            SOCK_DIAG_BY_FAMILY => out.extend(conn(&buf[hdr_end..msg_end], proto)),
            _ => {}
        }
        let Some(next) = off.checked_add(align(len)).filter(|&n| n <= buf.len()) else {
            return ParseStatus::More;
        };
        off = next;
    }
    ParseStatus::More
}

#[cfg(target_os = "linux")]
struct DiagSocket {
    fd: std::os::fd::OwnedFd,
    buf: Vec<u8>,
    seq: u32,
}

#[cfg(target_os = "linux")]
fn parse_tcp_compat(
    buf: &[u8],
    expected_seq: u32,
    include_listen: bool,
    conns: &mut Vec<Conn>,
    listeners: &mut Vec<(&'static str, super::ports::Socket)>,
) -> ParseStatus {
    let mut off = 0;
    while off < buf.len() {
        let Some(hdr_end) = off.checked_add(HDR).filter(|&e| e <= buf.len()) else {
            return ParseStatus::Invalid;
        };
        let (Some(len), Some(kind), Some(flags), Some(seq)) = (
            u32_at(buf, off),
            u16_at(buf, off + 4),
            u16_at(buf, off + 6),
            u32_at(buf, off + 8),
        ) else {
            return ParseStatus::Invalid;
        };
        let len = len as usize;
        if len < HDR {
            return ParseStatus::Invalid;
        }
        let Some(msg_end) = off.checked_add(len).filter(|&e| e <= buf.len()) else {
            return ParseStatus::Invalid;
        };
        if seq != expected_seq || flags & NLM_F_DUMP_INTR != 0 {
            return ParseStatus::Invalid;
        }
        match kind {
            NLMSG_DONE => return ParseStatus::Done,
            NLMSG_ERROR => return ParseStatus::Invalid,
            TCPDIAG_GETSOCK | SOCK_DIAG_BY_FAMILY => {
                let m = &buf[hdr_end..msg_end];
                if m.len() >= MSG && m[1] == TCP_LISTEN {
                    if include_listen {
                        if let Some(s) = listen_socket(m) {
                            listeners.push(("tcp", s));
                        }
                    }
                } else {
                    conns.extend(conn(m, "tcp"));
                }
            }
            _ => {}
        }
        let Some(next) = off.checked_add(align(len)).filter(|&n| n <= buf.len()) else {
            return ParseStatus::More;
        };
        off = next;
    }
    ParseStatus::More
}

type ListenSockets = Vec<(&'static str, super::ports::Socket)>;
type ScanResult = (Vec<Conn>, Option<ListenSockets>, bool);

#[cfg(target_os = "linux")]
impl DiagSocket {
    const DEADLINE: Duration = Duration::from_secs(1);

    fn open() -> Option<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        // SAFETY: socket() has no preconditions; the fd is owned below.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                libc::NETLINK_SOCK_DIAG,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: fd is a fresh descriptor nobody else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let tv = libc::timeval {
            tv_sec: Self::DEADLINE.as_secs() as libc::time_t,
            tv_usec: 0,
        };
        // SAFETY: tv outlives the call and the size is right.
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                &tv as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
        }
        Some(DiagSocket {
            fd,
            buf: vec![0u8; 64 * 1024],
            seq: 0,
        })
    }

    /// Asks the kernel for every socket of one family and protocol in `states`,
    /// with a one-second deadline. Returns `false` if the socket errored or
    /// timed out mid-dump (caller should discard it to avoid stale replies).
    fn dump(
        &mut self,
        family: u8,
        protocol: u8,
        states: u32,
        proto: &'static str,
        out: &mut Vec<Conn>,
    ) -> bool {
        use std::os::fd::AsRawFd;
        self.seq = self.seq.wrapping_add(1).max(1);
        // nlmsghdr, then inet_diag_req_v2 with an empty socket id (match all).
        let mut req = [0u8; HDR + 56];
        let len = req.len() as u32;
        req[0..4].copy_from_slice(&len.to_ne_bytes());
        req[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
        let flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
        req[6..8].copy_from_slice(&flags.to_ne_bytes());
        req[8..12].copy_from_slice(&self.seq.to_ne_bytes());
        req[16] = family;
        req[17] = protocol;
        if protocol == libc::IPPROTO_TCP as u8 {
            req[18] = 1 << (INET_DIAG_INFO - 1);
        }
        req[20..24].copy_from_slice(&states.to_ne_bytes());
        // SAFETY: an all-zero sockaddr_nl is valid; the kernel is port 0.
        let mut sa: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        sa.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        // SAFETY: req and sa are valid for the lengths given.
        let sent = unsafe {
            libc::sendto(
                self.fd.as_raw_fd(),
                req.as_ptr() as *const libc::c_void,
                req.len(),
                0,
                &sa as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if sent < 0 {
            return false;
        }
        let start = Instant::now();
        while start.elapsed() < Self::DEADLINE {
            // SAFETY: buf is valid for its length. MSG_TRUNC makes Linux return
            // the full datagram length so truncation is detectable.
            let n = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    self.buf.as_mut_ptr() as *mut libc::c_void,
                    self.buf.len(),
                    libc::MSG_TRUNC,
                )
            };
            if n <= 0 || n as usize > self.buf.len() {
                return false;
            }
            match parse(&self.buf[..n as usize], proto, self.seq, out) {
                ParseStatus::More => continue,
                ParseStatus::Done => return true,
                ParseStatus::Invalid => return false,
            }
        }
        false
    }

    /// Single-walk legacy `TCPDIAG_GETSOCK` dump returning both AF_INET and
    /// AF_INET6 TCP connections (and optionally `TCP_LISTEN` sockets).
    fn dump_tcp_compat(
        &mut self,
        include_listen: bool,
        conns: &mut Vec<Conn>,
        listeners: &mut Vec<(&'static str, super::ports::Socket)>,
    ) -> bool {
        use std::os::fd::AsRawFd;
        self.seq = self.seq.wrapping_add(1).max(1);
        // nlmsghdr (16) + struct inet_diag_req (60) = 76 bytes.
        let mut req = [0u8; HDR + 60];
        let len = req.len() as u32;
        req[0..4].copy_from_slice(&len.to_ne_bytes());
        req[4..6].copy_from_slice(&TCPDIAG_GETSOCK.to_ne_bytes());
        let flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
        req[6..8].copy_from_slice(&flags.to_ne_bytes());
        req[8..12].copy_from_slice(&self.seq.to_ne_bytes());
        req[16] = INET;
        req[19] = 1 << (INET_DIAG_INFO - 1);
        let states = TCP_STATES | if include_listen { 1 << TCP_LISTEN } else { 0 };
        req[68..72].copy_from_slice(&states.to_ne_bytes());
        // SAFETY: an all-zero sockaddr_nl is valid; the kernel is port 0.
        let mut sa: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        sa.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        // SAFETY: req and sa are valid for the lengths given.
        let sent = unsafe {
            libc::sendto(
                self.fd.as_raw_fd(),
                req.as_ptr() as *const libc::c_void,
                req.len(),
                0,
                &sa as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if sent < 0 {
            return false;
        }
        let start = Instant::now();
        while start.elapsed() < Self::DEADLINE {
            // SAFETY: buf is valid for its length.
            let n = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    self.buf.as_mut_ptr() as *mut libc::c_void,
                    self.buf.len(),
                    libc::MSG_TRUNC,
                )
            };
            if n <= 0 || n as usize > self.buf.len() {
                return false;
            }
            match parse_tcp_compat(
                &self.buf[..n as usize],
                self.seq,
                include_listen,
                conns,
                listeners,
            ) {
                ParseStatus::More => continue,
                ParseStatus::Done => return true,
                ParseStatus::Invalid => return false,
            }
        }
        false
    }

    fn scan(&mut self, include_listen: bool) -> ScanResult {
        let (tcp, udp) = (6u8, 17u8);
        let mut out = vec![];
        let mut listeners = vec![];
        let mut got_listen = false;
        let mut ok = true;
        if self.dump_tcp_compat(include_listen, &mut out, &mut listeners) {
            got_listen = include_listen;
            for family in [INET, INET6] {
                if !self.dump(family, udp, UDP_STATES, "udp", &mut out) {
                    ok = false;
                    break;
                }
            }
        } else {
            out.clear();
            listeners.clear();
            // Reopen after a failed compat dump so unread datagrams cannot
            // pollute the fallback dump on the same netlink socket.
            if let Some(fresh) = DiagSocket::open() {
                *self = fresh;
            } else {
                return (vec![], None, false);
            }
            for family in [INET, INET6] {
                if !self.dump(family, tcp, TCP_STATES, "tcp", &mut out) {
                    ok = false;
                    break;
                }
                if !self.dump(family, udp, UDP_STATES, "udp", &mut out) {
                    ok = false;
                    break;
                }
            }
        }
        out.retain(|c| c.inode != 0 && !c.remote.is_loopback() && !c.remote.is_unspecified());
        (out, got_listen.then_some(listeners), ok)
    }
}

/// Every connection off this machine: TCP with its byte counts, and UDP
/// sockets connected to a peer. Loopback and sockets no process holds are
/// left out.
#[cfg(target_os = "linux")]
pub fn scan() -> Vec<Conn> {
    let Some(mut sock) = DiagSocket::open() else {
        return vec![];
    };
    sock.scan(false).0
}

#[cfg(not(target_os = "linux"))]
pub fn scan() -> Vec<Conn> {
    vec![]
}

/// True when a busy socket owned by `euid` has no resolved pid yet, so
/// scanning `/proc/*/fd` sooner can identify it. Sockets belonging to other
/// users are unreadable without root and must not lower the scan TTL.
#[cfg(test)]
fn has_unknown_owner(
    conns: &[Conn],
    rates: &[(f64, f64)],
    owners: &HashMap<u64, u32>,
    euid: u32,
) -> bool {
    conns
        .iter()
        .zip(rates)
        .any(|(c, r)| c.uid == euid && r.0 + r.1 > 0.0 && !owners.contains_key(&c.inode))
}

/// Socket owners are looked up again this often.
const OWNERS_EVERY: Duration = Duration::from_secs(5);
/// Keep unresolved own-UID sockets cached for one owner interval (matching v0.11.5).
const UNRESOLVABLE_OWN_TTL: Duration = OWNERS_EVERY;
/// Keep unresolved other-UID sockets cached longer (unreadable without root).
const UNRESOLVABLE_OTHER_TTL: Duration = Duration::from_secs(60);
/// Full rescan interval to catch fds passed to already-existing processes.
const FULL_OWNER_RESCAN: Duration = Duration::from_secs(30);
/// Samples further apart than this (the drawer was closed) start the counts
/// over instead of crediting a connection's whole life to one second.
const STALE: Duration = Duration::from_secs(3);
/// Peers kept per app.
const PEERS: usize = 8;
/// The time constant of an app's smoothed rate, which orders the list so it
/// does not reshuffle every second.
const SMOOTH: f64 = 5.0;
/// An app whose last connection closed stays this long as a shadow, so the
/// list does not jump as short connections come and go.
const LINGER: Duration = Duration::from_secs(10);

fn current_euid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// An app seen recently.
#[derive(Debug)]
struct Seen {
    name: String,
    recent: f64,
    /// How long since its last connection closed.
    gone_for: Duration,
    gen: u64,
}

/// What one sample needs from the last: each socket's counters and who owns
/// which socket.
#[derive(Default)]
pub struct Tracker {
    prev: HashMap<u64, (u64, u64)>,
    next_prev: HashMap<u64, (u64, u64)>,
    prev_at: Option<Instant>,
    owners: HashMap<u64, u32>,
    owner_starts: HashMap<u32, u64>,
    last_listener_inodes: std::collections::HashSet<u64>,
    /// Inodes already looked up and not found in any readable `/proc/<pid>/fd`,
    /// mapped to `(recorded_at, other_uid)` so other-UID sockets do not force
    /// duplicate full `/proc/*/fd` scans every 5 s.
    unresolvable: HashMap<u64, (Instant, bool)>,
    last_other_scan: Option<Instant>,
    known_proc_pids: std::collections::HashSet<u32>,
    last_full_owner_scan: Option<Instant>,
    owners_at: Option<Instant>,
    names: HashMap<u32, Option<String>>,
    /// By lowercase name.
    seen: HashMap<String, Seen>,
    gen: u64,
    #[cfg(target_os = "linux")]
    diag: Option<DiagSocket>,
}

impl Tracker {
    #[cfg(target_os = "linux")]
    fn scan_reusing(&mut self, include_listen: bool) -> ScanResult {
        if self.diag.is_none() {
            self.diag = DiagSocket::open();
        }
        let Some(sock) = &mut self.diag else {
            return (vec![], None, false);
        };
        let (conns, listeners, ok) = sock.scan(include_listen);
        if !ok {
            self.diag = None;
        }
        (conns, listeners, ok)
    }

    #[cfg(not(target_os = "linux"))]
    fn scan_reusing(&mut self, _include_listen: bool) -> ScanResult {
        (vec![], None, false)
    }

    fn pid_start_time(proc_root: &Path, pid: u32) -> Option<u64> {
        let mut buf = [0u8; 512];
        let bytes =
            super::read_small_bytes(proc_root.join(pid.to_string()).join("stat"), &mut buf)?;
        let st = match std::str::from_utf8(bytes) {
            Ok(s) => super::cpu::parse_pid_stat_full(s),
            Err(_) => {
                let lossy = String::from_utf8_lossy(bytes);
                super::cpu::parse_pid_stat_full(&lossy)
            }
        }?;
        Some(st.start_time)
    }

    fn resolve_all(
        &mut self,
        proc_root: &Path,
        conns: &[Conn],
        extra_socks: Option<&[(&'static str, super::ports::Socket)]>,
        periodic: bool,
        table: Option<&apps::ProcTable>,
    ) {
        let now = Instant::now();
        let euid = current_euid();
        let mut live: std::collections::HashSet<u64> = std::collections::HashSet::with_capacity(
            conns.len() + extra_socks.map_or(self.last_listener_inodes.len(), |s| s.len()),
        );
        for c in conns {
            if c.inode != 0 {
                live.insert(c.inode);
            }
        }
        if let Some(socks) = extra_socks {
            self.last_listener_inodes.clear();
            for (_, s) in socks {
                if s.inode != 0 {
                    self.last_listener_inodes.insert(s.inode);
                    live.insert(s.inode);
                }
            }
        } else {
            live.extend(self.last_listener_inodes.iter().copied());
        }

        if periodic || self.owners_at.is_none() {
            self.owners_at = Some(now);
            self.names.clear();
            self.unresolvable.retain(|inode, (at, other)| {
                live.contains(inode)
                    && at.elapsed()
                        < if *other {
                            UNRESOLVABLE_OTHER_TTL
                        } else {
                            UNRESOLVABLE_OWN_TTL
                        }
            });
            let mut known_pids: Vec<u32> = self.owners.values().copied().collect();
            known_pids.sort_unstable_by(|a, b| b.cmp(a));
            known_pids.dedup();
            let mut pid_held: HashMap<u32, std::collections::HashSet<u64>> =
                HashMap::with_capacity(known_pids.len());
            let mut valid_starts: HashMap<u32, u64> = HashMap::with_capacity(known_pids.len());
            for pid in known_pids {
                let cur_start = match table {
                    Some(t) => t
                        .procs
                        .binary_search_by_key(&pid, |p| p.pid)
                        .ok()
                        .map(|idx| t.procs[idx].start_time),
                    None => Self::pid_start_time(proc_root, pid),
                };
                let Some(st) = cur_start else {
                    continue;
                };
                if matches!(self.owner_starts.get(&pid).copied(), Some(prev) if prev != 0 && prev != st)
                {
                    continue;
                }
                let mut held = std::collections::HashSet::new();
                super::ports::verify_pid_fds(proc_root, pid, &live, &mut held);
                valid_starts.insert(pid, st);
                pid_held.insert(pid, held);
            }
            // Drop owners whose pid exited, was reused, or closed the socket.
            self.owners
                .retain(|inode, pid| pid_held.get(pid).is_some_and(|held| held.contains(inode)));
            // Re-attribute any newly visible live socket held by a surviving
            // known pid; highest pid wins because `pid_held` iterates desc.
            let mut desc_pids: Vec<u32> = pid_held.keys().copied().collect();
            desc_pids.sort_unstable_by(|a, b| b.cmp(a));
            for pid in desc_pids {
                if let Some(held) = pid_held.get(&pid) {
                    for &inode in held {
                        let e = self.owners.entry(inode).or_insert(pid);
                        *e = (*e).max(pid);
                    }
                }
            }
            for (pid, st) in valid_starts {
                self.owner_starts.insert(pid, st);
            }
            // Scan PIDs spawned since the last periodic pass (plus a full rescan
            // every 30 s for fds passed to existing processes) so higher-PID
            // children sharing a parent's socket take ownership.
            let cur_pids: Vec<u32> = match table {
                Some(t) => t
                    .procs
                    .iter()
                    .filter(|p| !p.is_kthread)
                    .map(|p| p.pid)
                    .collect(),
                None => std::fs::read_dir(proc_root)
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                    .collect(),
            };
            let full_due = self
                .last_full_owner_scan
                .is_some_and(|t| t.elapsed() >= FULL_OWNER_RESCAN);
            let mut check_pids: Vec<u32> = if full_due {
                self.last_full_owner_scan = Some(now);
                cur_pids
                    .iter()
                    .copied()
                    .filter(|pid| !pid_held.contains_key(pid))
                    .collect()
            } else if !self.known_proc_pids.is_empty() {
                cur_pids
                    .iter()
                    .copied()
                    .filter(|pid| {
                        !pid_held.contains_key(pid) && !self.known_proc_pids.contains(pid)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            check_pids.sort_unstable_by(|a, b| b.cmp(a));
            let mut held = std::collections::HashSet::new();
            for pid in check_pids {
                super::ports::verify_pid_fds(proc_root, pid, &live, &mut held);
                for &inode in &held {
                    if self.owners.get(&inode).is_none_or(|&old| pid > old) {
                        self.owners.insert(inode, pid);
                        self.unresolvable.remove(&inode);
                        if let std::collections::hash_map::Entry::Vacant(e) =
                            self.owner_starts.entry(pid)
                        {
                            let st = match table {
                                Some(t) => t
                                    .procs
                                    .binary_search_by_key(&pid, |p| p.pid)
                                    .ok()
                                    .map(|idx| t.procs[idx].start_time),
                                None => Self::pid_start_time(proc_root, pid),
                            };
                            if let Some(st) = st {
                                e.insert(st);
                            }
                        }
                    }
                }
            }
            self.known_proc_pids = cur_pids.into_iter().collect();
            if self.last_full_owner_scan.is_none() {
                self.last_full_owner_scan = Some(now);
            }
        }

        let mut wanted: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut wanted_uids: HashMap<u64, u32> = HashMap::new();
        for c in conns {
            if c.inode != 0
                && !self.owners.contains_key(&c.inode)
                && !self.unresolvable.contains_key(&c.inode)
            {
                wanted.insert(c.inode);
                wanted_uids.insert(c.inode, c.uid);
            }
        }
        if let Some(socks) = extra_socks {
            for (_, s) in socks {
                if s.inode != 0
                    && !self.owners.contains_key(&s.inode)
                    && !self.unresolvable.contains_key(&s.inode)
                {
                    wanted.insert(s.inode);
                    wanted_uids.entry(s.inode).or_insert(s.uid);
                }
            }
        }
        self.owners.retain(|inode, _| live.contains(inode));
        self.unresolvable.retain(|inode, _| live.contains(inode));
        let active_pids: std::collections::HashSet<u32> = self.owners.values().copied().collect();
        self.owner_starts.retain(|pid, _| active_pids.contains(pid));

        if wanted.is_empty() {
            return;
        }
        let wanted_has_own_uid = wanted_uids.values().any(|&u| euid == 0 || u == euid);
        let mut hint_pids: Vec<u32> = self.owners.values().copied().collect();
        hint_pids.sort_unstable_by(|a, b| b.cmp(a));
        hint_pids.dedup();
        if !wanted_has_own_uid
            && self
                .last_other_scan
                .is_some_and(|t| t.elapsed() < OWNERS_EVERY)
        {
            super::ports::resolve_owners(
                proc_root,
                &mut wanted,
                &hint_pids,
                None,
                false,
                &mut self.owners,
            );
            for &pid in self.owners.values() {
                if let std::collections::hash_map::Entry::Vacant(e) = self.owner_starts.entry(pid) {
                    let st = match table {
                        Some(t) => t
                            .procs
                            .binary_search_by_key(&pid, |p| p.pid)
                            .ok()
                            .map(|idx| t.procs[idx].start_time),
                        None => Self::pid_start_time(proc_root, pid),
                    };
                    if let Some(st) = st {
                        e.insert(st);
                    }
                }
            }
            return;
        }
        if !wanted_has_own_uid {
            self.last_other_scan = Some(now);
        }
        let table_pids_desc: Option<Vec<u32>> =
            table.map(|t| t.procs.iter().rev().map(|p| p.pid).collect());
        super::ports::resolve_owners(
            proc_root,
            &mut wanted,
            &hint_pids,
            table_pids_desc.as_deref(),
            table.is_none() || wanted_has_own_uid,
            &mut self.owners,
        );
        for &pid in self.owners.values() {
            if let std::collections::hash_map::Entry::Vacant(e) = self.owner_starts.entry(pid) {
                let st = match table {
                    Some(t) => t
                        .procs
                        .binary_search_by_key(&pid, |p| p.pid)
                        .ok()
                        .map(|idx| t.procs[idx].start_time),
                    None => Self::pid_start_time(proc_root, pid),
                };
                if let Some(st) = st {
                    e.insert(st);
                }
            }
        }
        for inode in wanted {
            let other = euid != 0 && wanted_uids.get(&inode).copied().is_some_and(|u| u != euid);
            self.unresolvable.insert(inode, (now, other));
        }
    }

    /// Socket inode to the pid holding it, looked up again when older than
    /// `max_age`. The Ports tab reads it too.
    pub fn owners(&mut self, max_age: Duration) -> &HashMap<u64, u32> {
        if self.owners_at.is_none_or(|t| t.elapsed() >= max_age) {
            let socks = super::ports::scan_sockets();
            self.resolve_all(Path::new("/proc"), &[], Some(&socks), true, None);
        }
        &self.owners
    }

    /// Traffic and peers by app since the last call.
    pub fn sample(&mut self) -> Vec<NetApp> {
        let (conns, _, ok) = self.scan_reusing(false);
        self.sample_conns_inner(&conns, ok, None, None)
    }

    /// Fast path reusing the unified [`apps::ProcTable`] and resolving both
    /// active connections and listening ports in one owner pass.
    pub(crate) fn sample_with_procs_and_ports(
        &mut self,
        table: &apps::ProcTable,
        ports_due: bool,
    ) -> (Vec<NetApp>, Option<Vec<crate::model::Port>>) {
        let (conns, tcp_listeners, ok) = self.scan_reusing(ports_due);
        let extra_socks = if ports_due {
            Some(if let Some(mut tcp) = tcp_listeners {
                tcp.extend(super::ports::scan_udp_sockets());
                tcp
            } else {
                super::ports::scan_sockets()
            })
        } else {
            None
        };
        let net_apps = self.sample_conns_inner(&conns, ok, Some(table), extra_socks.as_deref());
        let ports = extra_socks.map(|s| super::ports::scan_with_sockets(s, &self.owners));
        (net_apps, ports)
    }

    fn sample_conns_inner(
        &mut self,
        conns: &[Conn],
        scan_ok: bool,
        table: Option<&apps::ProcTable>,
        extra_socks: Option<&[(&'static str, super::ports::Socket)]>,
    ) -> Vec<NetApp> {
        let now = Instant::now();
        let gap = self.prev_at.map(|t| now - t);
        let rates = if scan_ok {
            self.rates(conns, now)
        } else {
            vec![(0.0, 0.0); conns.len()]
        };
        let periodic = self.owners_at.is_none_or(|t| t.elapsed() >= OWNERS_EVERY);
        self.resolve_all(Path::new("/proc"), conns, extra_socks, periodic, table);
        let names: Vec<String> = conns.iter().map(|c| self.name(c, table)).collect();
        self.settle(group(conns, &rates, &names), gap)
    }

    /// Smooths each app's rate, keeps apps whose connections all closed as
    /// shadows for a while, and orders the list by the smoothed rate. `gap`
    /// is the time since the last sample.
    fn settle(&mut self, mut apps: Vec<NetApp>, gap: Option<Duration>) -> Vec<NetApp> {
        let gap = gap.filter(|g| *g <= STALE);
        if gap.is_none() {
            self.seen.clear();
        }
        self.gen = self.gen.wrapping_add(1);
        let gen = self.gen;
        let step = gap.unwrap_or_default();
        let alpha = 1.0 - (-step.as_secs_f64() / SMOOTH).exp();
        for a in &mut apps {
            let now = a.down + a.up;
            let key = a.name.to_lowercase();
            let e = if let Some(e) = self.seen.get_mut(&key) {
                e
            } else {
                self.seen.entry(key).or_insert_with(|| Seen {
                    name: a.name.clone(),
                    recent: now,
                    gone_for: Duration::ZERO,
                    gen,
                })
            };
            e.recent += alpha * (now - e.recent);
            e.gone_for = Duration::ZERO;
            e.gen = gen;
            a.recent = e.recent;
        }
        self.seen.retain(|_, e| {
            if e.gen == gen {
                return true;
            }
            e.gone_for += step;
            e.recent *= 1.0 - alpha;
            e.gone_for <= LINGER
        });
        for e in self.seen.values() {
            if e.gen != gen {
                apps.push(NetApp {
                    name: e.name.clone(),
                    recent: e.recent,
                    gone: true,
                    ..Default::default()
                });
            }
        }
        apps.sort_by(|x, y| {
            y.recent
                .partial_cmp(&x.recent)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(x.gone.cmp(&y.gone))
                .then((y.tcp + y.udp).cmp(&(x.tcp + x.udp)))
                .then(x.name.cmp(&y.name))
        });
        apps
    }

    /// Bytes per second (down, up) for each connection since the last
    /// sample. A connection new since then counts all its bytes.
    fn rates(&mut self, conns: &[Conn], now: Instant) -> Vec<(f64, f64)> {
        let gap = self.prev_at.map(|t| now - t);
        let fresh = gap.is_some_and(|g| g <= STALE);
        let secs = gap.map(|g| g.as_secs_f64()).unwrap_or(1.0).max(0.05);
        self.next_prev.clear();
        let rates = conns
            .iter()
            .map(|c| {
                let Some((up, down)) = c.bytes else {
                    return (0.0, 0.0);
                };
                self.next_prev.insert(c.cookie, (up, down));
                if !fresh {
                    return (0.0, 0.0);
                }
                let (pu, pd) = self.prev.get(&c.cookie).copied().unwrap_or((0, 0));
                (
                    down.saturating_sub(pd) as f64 / secs,
                    up.saturating_sub(pu) as f64 / secs,
                )
            })
            .collect();
        std::mem::swap(&mut self.prev, &mut self.next_prev);
        self.prev_at = Some(now);
        rates
    }

    fn name(&mut self, c: &Conn, table: Option<&apps::ProcTable>) -> String {
        let named = self.owners.get(&c.inode).and_then(|pid| {
            if let Some(cached) = self.names.get(pid) {
                return cached.clone();
            }
            let found = table
                .and_then(|t| t.app_name(*pid))
                .or_else(|| apps::name_of(*pid));
            self.names.insert(*pid, found.clone());
            found
        });
        named.unwrap_or_else(|| match c.uid {
            0 => "system".into(),
            uid => format!("uid {uid}"),
        })
    }
}

/// Folds connections into apps (by name, case-insensitively) and each app's
/// connections into peers. Busiest first, then most connections.
pub fn group(conns: &[Conn], rates: &[(f64, f64)], names: &[String]) -> Vec<NetApp> {
    struct AppAcc {
        name: String,
        down: f64,
        up: f64,
        tcp: usize,
        udp: usize,
        peers: HashMap<(&'static str, IpAddr, u16), (usize, f64, f64)>,
    }
    let mut apps: HashMap<String, AppAcc> = HashMap::new();
    for ((c, &(down, up)), name) in conns.iter().zip(rates).zip(names) {
        let lk = name.to_lowercase();
        let a = if let Some(a) = apps.get_mut(&lk) {
            a
        } else {
            apps.entry(lk).or_insert_with(|| AppAcc {
                name: name.clone(),
                down: 0.0,
                up: 0.0,
                tcp: 0,
                udp: 0,
                peers: HashMap::new(),
            })
        };
        a.down += down;
        a.up += up;
        if c.proto == "tcp" {
            a.tcp += 1;
        } else {
            a.udp += 1;
        }
        let p = a
            .peers
            .entry((c.proto, c.remote, c.port))
            .or_insert((0, 0.0, 0.0));
        p.0 += 1;
        p.1 += down;
        p.2 += up;
    }
    let busier = |a: (f64, usize), b: (f64, usize)| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.1.cmp(&a.1))
    };
    let mut out: Vec<NetApp> = Vec::with_capacity(apps.len());
    for a in apps.into_values() {
        let peer_count = a.peers.len();
        type PeerEntry = ((&'static str, IpAddr, u16), (usize, f64, f64));
        let mut peers_raw: Vec<PeerEntry> = a.peers.into_iter().collect();
        peers_raw.sort_by(|x, y| {
            busier((x.1 .1 + x.1 .2, x.1 .0), (y.1 .1 + y.1 .2, y.1 .0))
                .then_with(|| x.0 .1.to_string().cmp(&y.0 .1.to_string()))
        });
        peers_raw.truncate(PEERS);
        let peers = peers_raw
            .into_iter()
            .map(|((proto, remote, port), (conns, down, up))| Peer {
                proto: proto.into(),
                addr: remote.to_string(),
                port,
                conns,
                down,
                up,
            })
            .collect();
        out.push(NetApp {
            name: a.name,
            down: a.down,
            up: a.up,
            tcp: a.tcp,
            udp: a.udp,
            peers,
            peer_count,
            recent: 0.0,
            gone: false,
        });
    }
    out.sort_by(|x, y| {
        busier(
            (x.down + x.up, x.tcp + x.udp),
            (y.down + y.up, y.tcp + y.udp),
        )
        .then(x.name.cmp(&y.name))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real replies from a desktop, addresses rewritten to documentation
    // ranges: five established TCP connections to port 443 with tcp_info,
    // then NLMSG_DONE; and two connected UDP sockets.
    const TCP: &[u8] = include_bytes!("../../testdata/sock-diag-tcp.bin");
    const UDP: &[u8] = include_bytes!("../../testdata/sock-diag-udp.bin");

    #[test]
    fn reads_tcp_with_counters() {
        let mut out = vec![];
        assert_eq!(parse(TCP, "tcp", 1, &mut out), ParseStatus::Done);
        assert_eq!(out.len(), 5);
        let c = &out[0];
        assert_eq!(c.remote, "203.0.113.1".parse::<IpAddr>().unwrap());
        assert_eq!((c.port, c.uid, c.inode), (443, 1000, 18918141));
        // `ss -ti` said bytes_acked:14727 bytes_received:8973.
        assert_eq!(c.bytes, Some((14727, 8973)));
        assert_eq!(out[3].bytes, Some((34748252, 2207218)));
        assert!(out.iter().all(|c| c.cookie != 0));
    }

    #[test]
    fn reads_udp_without_counters() {
        let mut out = vec![];
        assert_eq!(parse(UDP, "udp", 1, &mut out), ParseStatus::Done);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|c| c.bytes.is_none() && c.proto == "udp"));
        assert_eq!(out[1].uid, 964);
    }

    #[test]
    fn a_cut_off_reply_is_not_done() {
        let mut out = vec![];
        // The first message alone: more is coming.
        let first = u32_at(TCP, 0).unwrap() as usize;
        assert_eq!(parse(&TCP[..first], "tcp", 1, &mut out), ParseStatus::More);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn parse_rejects_errors_seq_mismatch_dump_intr_and_bad_headers() {
        let mut out = vec![];
        // Sequence mismatch.
        assert_eq!(parse(TCP, "tcp", 99, &mut out), ParseStatus::Invalid);
        out.clear();

        // NLM_F_DUMP_INTR set on the first message.
        let mut intr = TCP.to_vec();
        let flags = u16_at(&intr, 6).unwrap() | NLM_F_DUMP_INTR;
        intr[6..8].copy_from_slice(&flags.to_ne_bytes());
        assert_eq!(parse(&intr, "tcp", 1, &mut out), ParseStatus::Invalid);
        out.clear();

        // NLMSG_ERROR frame.
        let mut err_msg = [0u8; HDR + 4];
        let err_len = err_msg.len() as u32;
        err_msg[0..4].copy_from_slice(&err_len.to_ne_bytes());
        err_msg[4..6].copy_from_slice(&NLMSG_ERROR.to_ne_bytes());
        err_msg[8..12].copy_from_slice(&7u32.to_ne_bytes());
        assert_eq!(parse(&err_msg, "tcp", 7, &mut out), ParseStatus::Invalid);

        // Truncated header (< 16 bytes) and lying message length.
        assert_eq!(parse(&[0u8; 8], "tcp", 1, &mut out), ParseStatus::Invalid);
        let mut bad_len = [0u8; HDR];
        bad_len[0..4].copy_from_slice(&4u32.to_ne_bytes());
        bad_len[8..12].copy_from_slice(&1u32.to_ne_bytes());
        assert_eq!(parse(&bad_len, "tcp", 1, &mut out), ParseStatus::Invalid);
        let mut over = [0u8; HDR];
        over[0..4].copy_from_slice(&64u32.to_ne_bytes());
        over[8..12].copy_from_slice(&1u32.to_ne_bytes());
        assert_eq!(parse(&over, "tcp", 1, &mut out), ParseStatus::Invalid);
    }

    #[test]
    fn mapped_addresses_read_as_ipv4() {
        let a: Ipv6Addr = "::ffff:192.0.2.7".parse().unwrap();
        assert_eq!(addr(INET6, &a.octets()), Some("192.0.2.7".parse().unwrap()));
        let b: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert_eq!(addr(INET6, &b.octets()), Some(IpAddr::V6(b)));
    }

    fn c(proto: &'static str, remote: &str, cookie: u64, bytes: Option<(u64, u64)>) -> Conn {
        Conn {
            proto,
            remote: remote.parse().unwrap(),
            port: 443,
            uid: 1000,
            inode: cookie,
            cookie,
            bytes,
        }
    }

    #[test]
    fn rates_need_a_recent_sample() {
        let mut t = Tracker::default();
        let t0 = Instant::now();
        let a = [c("tcp", "192.0.2.1", 1, Some((1000, 5000)))];
        // The first sample only sets the baseline.
        assert_eq!(t.rates(&a, t0), vec![(0.0, 0.0)]);
        let a2 = [
            c("tcp", "192.0.2.1", 1, Some((1500, 9000))),
            c("tcp", "192.0.2.2", 2, Some((100, 200))),
        ];
        let r = t.rates(&a2, t0 + Duration::from_secs(2));
        // 4000 down and 500 up over two seconds; the new one counts whole.
        assert_eq!(r, vec![(2000.0, 250.0), (100.0, 50.0)]);
        // After a long gap the counts start over.
        let r = t.rates(&a2, t0 + Duration::from_secs(60));
        assert_eq!(r, vec![(0.0, 0.0), (0.0, 0.0)]);
    }

    fn app(name: &str, down: f64) -> NetApp {
        NetApp {
            name: name.into(),
            down,
            tcp: 1,
            ..Default::default()
        }
    }

    #[test]
    fn apps_linger_as_shadows_and_hold_their_place() {
        let mut t = Tracker::default();
        let s = Some(Duration::from_secs(1));
        let out = t.settle(vec![app("Curl", 4000.0), app("Slack", 100.0)], None);
        assert_eq!(out[0].recent, 4000.0);
        // Curl goes quiet for a second: its smoothed rate still ranks first.
        let out = t.settle(vec![app("Curl", 0.0), app("Slack", 200.0)], s);
        assert_eq!(out[0].name, "Curl");
        assert!(out[0].recent > 3000.0 && out[0].recent < 4000.0);
        // Its connection closes: a shadow, still there.
        let out = t.settle(vec![app("Slack", 200.0)], s);
        let curl = out.iter().find(|a| a.name == "Curl").unwrap();
        assert!(curl.gone && curl.tcp == 0 && curl.down == 0.0);
        // Ten seconds on, it is gone.
        let mut out = vec![];
        for _ in 0..10 {
            out = t.settle(vec![app("Slack", 200.0)], s);
        }
        assert_eq!(out.len(), 1);
        // A long gap (the drawer was closed) forgets everything.
        t.settle(vec![app("Curl", 1.0)], s);
        let out = t.settle(vec![app("Slack", 5.0)], Some(Duration::from_secs(60)));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].recent, 5.0);
    }

    #[test]
    fn groups_by_app_and_peer() {
        let conns = [
            c("tcp", "192.0.2.1", 1, Some((0, 0))),
            c("tcp", "192.0.2.1", 2, Some((0, 0))),
            c("udp", "192.0.2.9", 3, None),
            c("tcp", "198.51.100.4", 4, Some((0, 0))),
        ];
        let rates = [(10.0, 1.0), (5.0, 0.0), (0.0, 0.0), (0.0, 0.0)];
        let names = ["Chrome", "chrome", "Chrome", "Slack"].map(String::from);
        let apps = group(&conns, &rates, &names);
        assert_eq!(apps.len(), 2);
        let chrome = &apps[0];
        assert_eq!(
            (chrome.name.as_str(), chrome.tcp, chrome.udp),
            ("Chrome", 2, 1)
        );
        assert_eq!((chrome.down, chrome.up), (15.0, 1.0));
        assert_eq!(chrome.peers[0].addr, "192.0.2.1");
        assert_eq!(chrome.peers[0].conns, 2);
        assert_eq!(chrome.peers[1].proto, "udp");
        assert_eq!(apps[1].name, "Slack");
        assert_eq!(chrome.peer_count, 2);
        assert_eq!(chrome.peers_text(1), "192.0.2.1:443 +1");
        assert_eq!(chrome.peers[1].endpoint(), "192.0.2.9:443/udp");
        assert_eq!(chrome.counts(), "2 TCP · 1 UDP");
    }

    #[test]
    fn unknown_owner_ignores_other_uids() {
        let mut root_sock = c("tcp", "192.0.2.1", 10, Some((10, 20)));
        root_sock.uid = 0;
        let mut my_sock = c("tcp", "192.0.2.2", 11, Some((10, 20)));
        my_sock.uid = 1000;
        let owners = HashMap::new();
        assert!(!has_unknown_owner(
            &[root_sock],
            &[(100.0, 50.0)],
            &owners,
            1000
        ));
        assert!(has_unknown_owner(
            &[my_sock.clone()],
            &[(100.0, 0.0)],
            &owners,
            1000
        ));
        assert!(!has_unknown_owner(
            &[my_sock.clone()],
            &[(0.0, 0.0)],
            &owners,
            1000
        ));
        let known = HashMap::from([(my_sock.inode, 4242)]);
        assert!(!has_unknown_owner(
            &[my_sock],
            &[(100.0, 0.0)],
            &known,
            1000
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tcp_compat_listeners_match_proc_net() {
        let Some(mut sock) = DiagSocket::open() else {
            return;
        };
        // Bind our own listeners so the test stays deterministic in an empty
        // container and alongside parallel tests binding ephemeral ports.
        let mut owned = Vec::new();
        if let Ok(l) = std::net::TcpListener::bind("127.0.0.1:0") {
            owned.push(l);
        }
        if let Ok(l) = std::net::TcpListener::bind("[::1]:0") {
            owned.push(l);
        }
        assert!(!owned.is_empty(), "could not bind loopback TCP listener");
        let owned_addrs: Vec<(IpAddr, u16)> = owned
            .iter()
            .map(|l| {
                let a = l.local_addr().unwrap();
                (a.ip(), a.port())
            })
            .collect();

        let mut conns = vec![];
        let mut nl_listen = vec![];
        if !sock.dump_tcp_compat(true, &mut conns, &mut nl_listen) {
            return;
        }
        let proc_listen: std::collections::BTreeMap<(IpAddr, u16), u64> =
            super::super::ports::scan_sockets()
                .into_iter()
                .filter(|(p, _)| *p == "tcp")
                .map(|(_, s)| ((s.addr, s.port), s.inode))
                .collect();
        let compat_listen: std::collections::BTreeMap<(IpAddr, u16), u64> = nl_listen
            .into_iter()
            .filter(|(_, s)| s.inode != 0)
            .map(|(_, s)| ((s.addr, s.port), s.inode))
            .collect();
        for key in owned_addrs {
            let p_inode = proc_listen.get(&key).copied();
            let c_inode = compat_listen.get(&key).copied();
            assert!(
                p_inode.is_some() && p_inode == c_inode,
                "TCPDIAG_GETSOCK listener mismatch on {key:?}: proc={p_inode:?} compat={c_inode:?}"
            );
        }
        drop(owned);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reverify_drops_closed_socket_and_transfers_to_child() {
        let root = std::env::temp_dir().join(format!("rh-conns-reverify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let p_fd = root.join("100/fd");
        let c_fd = root.join("200/fd");
        std::fs::create_dir_all(&p_fd).unwrap();
        std::fs::create_dir_all(&c_fd).unwrap();
        let stat_line = |pid: u32, start: u64| {
            format!("{pid} (app) S 1 1 1 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 {start} 0 0 0")
        };
        std::fs::write(root.join("100/stat"), stat_line(100, 1000)).unwrap();
        std::fs::write(root.join("200/stat"), stat_line(200, 2000)).unwrap();
        std::os::unix::fs::symlink("socket:[424242]", p_fd.join("3")).unwrap();
        let sock = super::super::ports::Socket {
            addr: "127.0.0.1".parse().unwrap(),
            port: 9090,
            uid: current_euid(),
            inode: 424242,
        };
        let extra = [("tcp", sock)];
        let mut t = Tracker::default();
        t.resolve_all(&root, &[], Some(&extra), true, None);
        assert_eq!(t.owners.get(&424242), Some(&100));

        // Parent closes socket; child keeps it.
        std::fs::remove_file(p_fd.join("3")).unwrap();
        std::os::unix::fs::symlink("socket:[424242]", c_fd.join("3")).unwrap();
        t.resolve_all(&root, &[], Some(&extra), true, None);
        assert_eq!(t.owners.get(&424242), Some(&200));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_socket_switches_when_child_already_owns_another() {
        let root = std::env::temp_dir().join(format!("rh-conns-owned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mk = |pid: u32, start: u64, inodes: &[u64]| {
            let fd = root.join(format!("{pid}/fd"));
            std::fs::create_dir_all(&fd).unwrap();
            std::fs::write(
                root.join(format!("{pid}/stat")),
                format!("{pid} (app) S 1 1 1 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 {start} 0 0 0"),
            )
            .unwrap();
            for (i, n) in inodes.iter().enumerate() {
                std::os::unix::fs::symlink(format!("socket:[{n}]"), fd.join((i + 3).to_string()))
                    .unwrap();
            }
        };
        let sock = |inode| {
            (
                "tcp",
                super::super::ports::Socket {
                    addr: "127.0.0.1".parse().unwrap(),
                    port: 9091,
                    uid: current_euid(),
                    inode,
                },
            )
        };
        mk(100, 1000, &[1]);
        let mut t = Tracker::default();
        t.resolve_all(&root, &[], Some(&[sock(1)]), true, None);
        mk(200, 2000, &[1, 2]);
        // Between passes the child's own socket resolves first.
        t.resolve_all(&root, &[], Some(&[sock(1), sock(2)]), false, None);
        assert_eq!(t.owners.get(&2), Some(&200));
        t.resolve_all(&root, &[], Some(&[sock(1), sock(2)]), true, None);
        t.last_full_owner_scan = Instant::now().checked_sub(FULL_OWNER_RESCAN);
        t.resolve_all(&root, &[], Some(&[sock(1), sock(2)]), true, None);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(t.owners.get(&1), Some(&200));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_socket_switches_to_higher_pid_child_while_parent_keeps_fd() {
        let root = std::env::temp_dir().join(format!("rh-conns-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let p_fd = root.join("100/fd");
        let c_fd = root.join("200/fd");
        std::fs::create_dir_all(&p_fd).unwrap();
        let stat_line = |pid: u32, start: u64| {
            format!("{pid} (app) S 1 1 1 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 {start} 0 0 0")
        };
        std::fs::write(root.join("100/stat"), stat_line(100, 1000)).unwrap();
        std::os::unix::fs::symlink("socket:[424242]", p_fd.join("3")).unwrap();
        let sock = super::super::ports::Socket {
            addr: "127.0.0.1".parse().unwrap(),
            port: 9091,
            uid: current_euid(),
            inode: 424242,
        };
        let extra = [("tcp", sock)];
        let mut t = Tracker::default();
        t.resolve_all(&root, &[], Some(&extra), true, None);
        assert_eq!(t.owners.get(&424242), Some(&100));

        // Child inherits the socket while parent still holds its copy.
        std::fs::create_dir_all(&c_fd).unwrap();
        std::fs::write(root.join("200/stat"), stat_line(200, 2000)).unwrap();
        std::os::unix::fs::symlink("socket:[424242]", c_fd.join("3")).unwrap();
        t.resolve_all(&root, &[], Some(&extra), true, None);
        assert_eq!(t.owners.get(&424242), Some(&200));
        let _ = std::fs::remove_dir_all(&root);
    }
}
