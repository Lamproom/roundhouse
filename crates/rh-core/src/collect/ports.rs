//! Listening ports: which process holds `:5173`, which directory it runs in,
//! and whether it listens on every interface or only on this machine. All
//! from `/proc/net/{tcp,udp}{,6}` and each process's open sockets.
//!
//! Exposure is the point. A dev server bound to `0.0.0.0` answers anyone on
//! the café Wi-Fi; one bound to `127.0.0.1` answers only this machine.

use super::read;
use crate::model::Port;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::OnceLock;

/// One socket from a `/proc/net` table.
#[derive(Debug, Clone, PartialEq)]
pub struct Socket {
    pub addr: IpAddr,
    pub port: u16,
    pub uid: u32,
    pub inode: u64,
}

fn hex_addr(s: &str) -> Option<IpAddr> {
    match s.len() {
        8 => Some(IpAddr::V4(Ipv4Addr::from(
            u32::from_str_radix(s, 16).ok()?.swap_bytes(),
        ))),
        32 => {
            // Four 32-bit words, each in host (little-endian) order.
            let mut b = [0u8; 16];
            for w in 0..4 {
                let v = u32::from_str_radix(&s[w * 8..w * 8 + 8], 16).ok()?;
                b[w * 4..w * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            Some(IpAddr::V6(Ipv6Addr::from(b)))
        }
        _ => None,
    }
}

/// Sockets in `state` (`0A` listening for TCP, `07` for a bound UDP socket)
/// from one `/proc/net` table.
pub fn parse_table(text: &str, state: &str) -> Vec<Socket> {
    let mut out = Vec::new();
    for l in text.lines().skip(1) {
        let mut it = l.split_whitespace();
        let Some(local) = it.nth(1) else { continue };
        let Some(remote) = it.next() else { continue };
        let Some(st) = it.next() else { continue };
        if st != state {
            continue;
        }
        // A UDP socket with a peer is a client, not a service.
        if state == "07" && !remote.ends_with(":0000") {
            continue;
        }
        let Some(uid_s) = it.nth(3) else { continue };
        let Some(inode_s) = it.nth(1) else { continue };
        let Some((a, p)) = local.split_once(':') else {
            continue;
        };
        let (Some(addr), Ok(port), Ok(uid), Ok(inode)) = (
            hex_addr(a),
            u16::from_str_radix(p, 16),
            uid_s.parse(),
            inode_s.parse(),
        ) else {
            continue;
        };
        out.push(Socket {
            addr,
            port,
            uid,
            inode,
        });
    }
    out
}

/// Who can reach an address: `all` (every interface), `loopback` (only this
/// machine) or `address` (one interface's address).
pub fn exposure(addr: IpAddr) -> &'static str {
    let mapped = match addr {
        IpAddr::V6(a) => a.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(addr),
        a => a,
    };
    if mapped.is_unspecified() {
        "all"
    } else if mapped.is_loopback() {
        "loopback"
    } else {
        "address"
    }
}

#[cfg(target_os = "linux")]
fn open_pid_fds(proc_root: &Path, pid: u32) -> *mut libc::DIR {
    if proc_root == Path::new("/proc") {
        let mut path = [0u8; 32];
        let n = {
            use std::io::Write;
            let mut cur = std::io::Cursor::new(&mut path[..31]);
            if write!(cur, "/proc/{pid}/fd").is_err() {
                return std::ptr::null_mut();
            }
            cur.position() as usize
        };
        path[n] = 0;
        // SAFETY: path is NUL-terminated; opendir returns null on error.
        unsafe { libc::opendir(path.as_ptr().cast::<libc::c_char>()) }
    } else {
        use std::os::unix::ffi::OsStrExt;
        let Ok(cpath) = std::ffi::CString::new(
            proc_root
                .join(pid.to_string())
                .join("fd")
                .as_os_str()
                .as_bytes(),
        ) else {
            return std::ptr::null_mut();
        };
        // SAFETY: cpath is NUL-terminated; opendir returns null on error.
        unsafe { libc::opendir(cpath.as_ptr()) }
    }
}

#[cfg(target_os = "linux")]
fn parse_socket_inode(link: &[u8]) -> Option<u64> {
    let rest = link.strip_prefix(b"socket:[")?.strip_suffix(b"]")?;
    if rest.is_empty() {
        return None;
    }
    let mut inode = 0u64;
    for &d in rest {
        if d.is_ascii_digit() {
            inode = inode.saturating_mul(10).saturating_add((d - b'0') as u64);
        } else {
            return None;
        }
    }
    Some(inode)
}

#[cfg(target_os = "linux")]
fn scan_pid_fds(
    proc_root: &Path,
    pid: u32,
    wanted: &mut std::collections::HashSet<u64>,
    out: &mut HashMap<u64, u32>,
) {
    use std::ffi::CStr;
    if wanted.is_empty() {
        return;
    }
    let dirp = open_pid_fds(proc_root, pid);
    if dirp.is_null() {
        return;
    }
    // SAFETY: dirp is valid and open.
    let dir_fd = unsafe { libc::dirfd(dirp) };
    let mut link_buf = [0u8; 48];
    if dir_fd >= 0 {
        loop {
            // SAFETY: dirp is valid; returned pointer is owned by libc until closedir.
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                break;
            }
            // SAFETY: ent is non-null and d_name is NUL-terminated.
            let name_ptr = unsafe { (*ent).d_name.as_ptr() };
            let name = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            // CRITICAL: readlinkat never follows symlinks onto hung NFS/FUSE mounts.
            // SAFETY: dir_fd, name_ptr, and link_buf are valid.
            let len = unsafe {
                libc::readlinkat(
                    dir_fd,
                    name_ptr,
                    link_buf.as_mut_ptr().cast::<libc::c_char>(),
                    link_buf.len(),
                )
            };
            if len > 9 && (len as usize) < link_buf.len() {
                if let Some(inode) = parse_socket_inode(&link_buf[..len as usize]) {
                    if wanted.remove(&inode) {
                        out.insert(inode, pid);
                        if wanted.is_empty() {
                            break;
                        }
                    }
                }
            }
        }
    }
    // SAFETY: dirp was returned by opendir and is closed once.
    unsafe { libc::closedir(dirp) };
}

/// Checks which socket inodes in `live` are currently held by `pid` without
/// following any fd symlinks.
#[cfg(target_os = "linux")]
pub(crate) fn verify_pid_fds(
    proc_root: &Path,
    pid: u32,
    live: &std::collections::HashSet<u64>,
    held: &mut std::collections::HashSet<u64>,
) {
    use std::ffi::CStr;
    held.clear();
    if live.is_empty() {
        return;
    }
    let dirp = open_pid_fds(proc_root, pid);
    if dirp.is_null() {
        return;
    }
    // SAFETY: dirp is valid and open.
    let dir_fd = unsafe { libc::dirfd(dirp) };
    let mut link_buf = [0u8; 48];
    if dir_fd >= 0 {
        loop {
            // SAFETY: dirp is valid; returned pointer is owned by libc until closedir.
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                break;
            }
            // SAFETY: ent is non-null and d_name is NUL-terminated.
            let name_ptr = unsafe { (*ent).d_name.as_ptr() };
            let name = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            // CRITICAL: readlinkat never follows symlinks onto hung NFS/FUSE mounts.
            // SAFETY: dir_fd, name_ptr, and link_buf are valid.
            let len = unsafe {
                libc::readlinkat(
                    dir_fd,
                    name_ptr,
                    link_buf.as_mut_ptr().cast::<libc::c_char>(),
                    link_buf.len(),
                )
            };
            if len > 9 && (len as usize) < link_buf.len() {
                if let Some(inode) = parse_socket_inode(&link_buf[..len as usize]) {
                    if live.contains(&inode) {
                        held.insert(inode);
                    }
                }
            }
        }
    }
    // SAFETY: dirp was returned by opendir and is closed once.
    unsafe { libc::closedir(dirp) };
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn verify_pid_fds(
    _proc_root: &Path,
    _pid: u32,
    _live: &std::collections::HashSet<u64>,
    held: &mut std::collections::HashSet<u64>,
) {
    held.clear();
}

/// Resolves only the socket inodes in `wanted`, probing hint PIDs (expected
/// descending) first, then optional `extra_pids_desc`, then optionally scanning
/// `proc_root` in descending PID order, stopping once `wanted` is empty.
#[cfg(target_os = "linux")]
pub(crate) fn resolve_owners(
    proc_root: &Path,
    wanted: &mut std::collections::HashSet<u64>,
    hint_pids: &[u32],
    extra_pids_desc: Option<&[u32]>,
    allow_proc_fallback: bool,
    out: &mut HashMap<u64, u32>,
) {
    if wanted.is_empty() {
        return;
    }
    let mut visited = std::collections::HashSet::with_capacity(hint_pids.len());
    for &pid in hint_pids {
        if visited.insert(pid) {
            scan_pid_fds(proc_root, pid, wanted, out);
            if wanted.is_empty() {
                return;
            }
        }
    }
    if let Some(pids) = extra_pids_desc {
        for &pid in pids {
            if visited.insert(pid) {
                scan_pid_fds(proc_root, pid, wanted, out);
                if wanted.is_empty() {
                    return;
                }
            }
        }
    }
    if !allow_proc_fallback {
        return;
    }
    let Ok(rd) = std::fs::read_dir(proc_root) else {
        return;
    };
    let mut pids: Vec<u32> = Vec::with_capacity(512);
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        if !visited.contains(&pid) {
            pids.push(pid);
        }
    }
    pids.sort_unstable_by(|a, b| b.cmp(a));
    for pid in pids {
        scan_pid_fds(proc_root, pid, wanted, out);
        if wanted.is_empty() {
            return;
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn resolve_owners(
    _proc_root: &Path,
    _wanted: &mut std::collections::HashSet<u64>,
    _hint_pids: &[u32],
    _extra_pids_desc: Option<&[u32]>,
    _allow_proc_fallback: bool,
    _out: &mut HashMap<u64, u32>,
) {
}

fn home_str() -> &'static str {
    static HOME: OnceLock<String> = OnceLock::new();
    HOME.get_or_init(|| crate::paths::home().to_string_lossy().into_owned())
}

/// Reads listening/bound sockets from `/proc/net/{tcp,tcp6,udp,udp6}`.
pub(crate) fn scan_sockets() -> Vec<(&'static str, Socket)> {
    let net = Path::new("/proc/net");
    let mut socks: Vec<(&'static str, Socket)> = Vec::new();
    for (proto, files, state) in [
        ("tcp", ["tcp", "tcp6"], "0A"),
        ("udp", ["udp", "udp6"], "07"),
    ] {
        for f in files {
            if let Some(t) = read(net.join(f)) {
                socks.extend(
                    parse_table(&t, state)
                        .into_iter()
                        .filter(|s| proto == "tcp" || s.port < 32768)
                        .map(|s| (proto, s)),
                );
            }
        }
    }
    socks
}

/// Reads bound UDP service sockets from `/proc/net/{udp,udp6}` only (used when
/// TCP listeners were already gathered by `TCPDIAG_GETSOCK`).
pub(crate) fn scan_udp_sockets() -> Vec<(&'static str, Socket)> {
    let net = Path::new("/proc/net");
    let mut socks: Vec<(&'static str, Socket)> = Vec::new();
    for f in ["udp", "udp6"] {
        if let Some(t) = read(net.join(f)) {
            socks.extend(
                parse_table(&t, "07")
                    .into_iter()
                    .filter(|s| s.port < 32768)
                    .map(|s| ("udp", s)),
            );
        }
    }
    socks
}

/// Every listening TCP port and bound UDP service port (below the ephemeral
/// range), with its process and directory where we can see them. One line
/// per process and port: IPv4 and IPv6 sockets fold together, keeping the
/// widest exposure. `owners` maps socket inodes to pids.
pub fn scan(owners: &HashMap<u64, u32>) -> Vec<Port> {
    scan_with_sockets(scan_sockets(), owners)
}

pub(crate) fn scan_with_sockets(
    socks: Vec<(&'static str, Socket)>,
    owners: &HashMap<u64, u32>,
) -> Vec<Port> {
    let home = home_str();
    let rank = |e: &str| match e {
        "all" => 2,
        "address" => 1,
        _ => 0,
    };
    // Deduplicate `(proto, port, pid)` before reading `/proc/<pid>/{comm,cwd}`.
    let mut out: Vec<Port> = Vec::with_capacity(socks.len());
    let mut is_v4: Vec<bool> = Vec::with_capacity(socks.len());
    for (proto, s) in socks {
        let pid = owners.get(&s.inode).copied();
        let exp = exposure(s.addr);
        if let Some(idx) = out
            .iter()
            .position(|p| p.proto == proto && p.port == s.port && p.pid == pid)
        {
            let r_new = rank(exp);
            let r_old = rank(&out[idx].exposure);
            if r_new > r_old || (r_new == r_old && s.addr.is_ipv4() && !is_v4[idx]) {
                out[idx].exposure = exp.into();
                out[idx].addr = s.addr.to_string();
                is_v4[idx] = s.addr.is_ipv4();
            }
            continue;
        }
        is_v4.push(s.addr.is_ipv4());
        out.push(Port {
            proto: proto.into(),
            port: s.port,
            addr: s.addr.to_string(),
            exposure: exp.into(),
            uid: s.uid,
            pid,
            process: None,
            cwd: None,
        });
    }
    let mut pid_info: HashMap<u32, (Option<String>, Option<String>)> = HashMap::new();
    let mut comm_buf = [0u8; 64];
    for p in &mut out {
        let Some(pid) = p.pid else { continue };
        let (proc_name, cwd) = if let Some(entry) = pid_info.get(&pid) {
            entry
        } else {
            let proc_name = super::read_small_bytes(format!("/proc/{pid}/comm"), &mut comm_buf)
                .map(|b| {
                    let s = String::from_utf8_lossy(b);
                    crate::printable_cow(s.trim()).into_owned()
                })
                .filter(|s| !s.is_empty());
            let cwd = std::fs::read_link(format!("/proc/{pid}/cwd"))
                .ok()
                .map(|c| crate::printable(&c.to_string_lossy()))
                .filter(|c| c != "/" && c != home);
            pid_info.entry(pid).or_insert((proc_name, cwd))
        };
        p.process = proc_name.clone();
        p.cwd = cwd.clone();
    }
    out.sort_by(|a, b| {
        rank(&b.exposure)
            .cmp(&rank(&a.exposure))
            .then(a.port.cmp(&b.port))
            .then(a.proto.cmp(&b.proto))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // From a desktop running sshd, a loopback service and CUPS.
    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:A435 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1233864 2 00000000d064b672 100 0 0 10 0
   1: 0100007F:9337 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12254624 2 000000005d921ea5 100 0 0 10 0
   2: 3301A8C0:01BB 6E4A7D8E:C350 01 00000000:00000000 00:00000000 00000000  1000        0 35194 1 00000000de3ea092 100 0 0 10 0
";
    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 13169 1 000000007ba683c0 100 0 0 10 0
   1: 00000000000000000000000001000000:0277 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 10620 1 0000000062d4d547 100 0 0 10 5
";
    const UDP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops
 1359: FB0000E0:14E9 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 14294352 2 000000009356e5ad 0
 1360: 3301A8C0:D2F0 08080808:0035 07 00000000:00000000 00:00000000 00000000  1000        0 14294353 2 000000009356e5ad 0
";

    #[test]
    fn reads_listeners() {
        let t = parse_table(TCP, "0A");
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].addr, "127.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!((t[0].port, t[0].uid, t[0].inode), (42037, 0, 1233864));
        let t6 = parse_table(TCP6, "0A");
        assert_eq!(t6[0].addr, "::".parse::<IpAddr>().unwrap());
        assert_eq!(t6[0].port, 22);
        assert_eq!(t6[1].addr, "::1".parse::<IpAddr>().unwrap());
        assert_eq!(t6[1].port, 631);
        // mDNS on its multicast group; the DNS client with a peer is skipped.
        let u = parse_table(UDP, "07");
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].addr, "224.0.0.251".parse::<IpAddr>().unwrap());
        assert_eq!(u[0].port, 5353);
    }

    #[test]
    fn exposure_levels() {
        assert_eq!(exposure("0.0.0.0".parse().unwrap()), "all");
        assert_eq!(exposure("::".parse().unwrap()), "all");
        assert_eq!(exposure("127.0.0.1".parse().unwrap()), "loopback");
        assert_eq!(exposure("::ffff:127.0.0.1".parse().unwrap()), "loopback");
        assert_eq!(exposure("192.168.1.51".parse().unwrap()), "address");
    }

    #[test]
    fn equal_exposure_prefers_ipv4() {
        let v6 = Socket {
            addr: "::".parse().unwrap(),
            port: 8080,
            uid: 1000,
            inode: 1,
        };
        let v4 = Socket {
            addr: "0.0.0.0".parse().unwrap(),
            port: 8080,
            uid: 1000,
            inode: 2,
        };
        let owners = HashMap::new();
        let ports = scan_with_sockets(vec![("tcp", v6), ("tcp", v4)], &owners);
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].addr, "0.0.0.0");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resolve_owners_prefers_highest_pid_and_verify_checks_fds() {
        let root = std::env::temp_dir().join(format!("rh-ports-owners-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fd1 = root.join("100/fd");
        let fd2 = root.join("200/fd");
        std::fs::create_dir_all(&fd1).unwrap();
        std::fs::create_dir_all(&fd2).unwrap();
        std::os::unix::fs::symlink("socket:[777]", fd1.join("3")).unwrap();
        std::os::unix::fs::symlink("socket:[777]", fd2.join("4")).unwrap();

        let mut wanted = std::collections::HashSet::from([777u64]);
        let mut out = HashMap::new();
        resolve_owners(&root, &mut wanted, &[], None, true, &mut out);
        assert_eq!(out.get(&777), Some(&200));

        let live = std::collections::HashSet::from([777u64]);
        let mut held = std::collections::HashSet::new();
        verify_pid_fds(&root, 200, &live, &mut held);
        assert!(held.contains(&777));
        std::fs::remove_file(fd2.join("4")).unwrap();
        verify_pid_fds(&root, 200, &live, &mut held);
        assert!(!held.contains(&777));
        let _ = std::fs::remove_dir_all(&root);
    }
}
