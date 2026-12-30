//! Failed systemd units, system and user, asked for over D-Bus on a helper
//! thread. It speaks just enough of the protocol for one call
//! (`ListUnitsFiltered`), so no library and no `systemctl`.
//!
//! A one-off from `systemd-run` (a build, a scope) is not a service, and its
//! failing is its caller's business: transient units are left out.

use crate::model::FailedUnit;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
const DEADLINE: Duration = Duration::from_secs(2);
const OPEN_EVERY: Duration = Duration::from_secs(10);
const CLOSED_EVERY: Duration = Duration::from_secs(60);
/// Consecutive bus failures before reporting systemd units as unwatched.
const UNWATCHED_MISSES: u32 = 3;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnitsReading {
    pub units: Vec<FailedUnit>,
    pub system_stale: bool,
    pub user_stale: bool,
    pub unwatched: bool,
}

#[derive(Debug, Default)]
struct BusState {
    units: Vec<FailedUnit>,
    misses: u32,
}

fn apply_bus(state: &mut BusState, reply: Option<Vec<FailedUnit>>) -> bool {
    match reply {
        Some(units) => {
            state.units = units;
            state.misses = 0;
            false
        }
        None => {
            state.misses = state.misses.saturating_add(1);
            true
        }
    }
}

/// A cursor over a little-endian D-Bus body.
struct Body<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Body<'a> {
    fn align(&mut self, n: usize) {
        self.at = self.at.next_multiple_of(n);
    }

    fn u32(&mut self) -> Option<u32> {
        self.align(4);
        let v = u32::from_le_bytes(self.b.get(self.at..self.at + 4)?.try_into().ok()?);
        self.at += 4;
        Some(v)
    }

    /// A string or an object path: its length, its bytes and a NUL.
    fn str(&mut self) -> Option<&'a str> {
        let n = self.u32()? as usize;
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n + 1;
        std::str::from_utf8(s).ok()
    }
}

/// One unit in a list from systemd.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Listed {
    pub name: String,
    pub about: String,
    /// `loaded`, `not-found`.
    pub load: String,
    /// `active`, `inactive`, `failed`.
    pub active: String,
}

/// The units in a `ListUnitsFiltered` or `ListUnitsByNames` reply
/// (`a(ssssssouso)`).
pub fn parse_units(body: &[u8]) -> Option<Vec<Listed>> {
    let mut b = Body { b: body, at: 0 };
    let len = b.u32()? as usize;
    b.align(8);
    let end = b.at.checked_add(len)?;
    if end > body.len() {
        return None;
    }
    let mut out = vec![];
    while b.at < end {
        b.align(8);
        let (name, about, load, active) = (b.str()?, b.str()?, b.str()?, b.str()?);
        // Its sub state, what it follows, its path.
        for _ in 0..3 {
            b.str()?;
        }
        b.u32()?;
        b.str()?;
        b.str()?;
        out.push(Listed {
            name: crate::printable(name),
            about: crate::printable(about),
            load: crate::printable(load),
            active: crate::printable(active),
        });
    }
    Some(out)
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    while !b.len().is_multiple_of(4) {
        b.push(0);
    }
    b.extend((s.len() as u32).to_le_bytes());
    b.extend(s.as_bytes());
    b.push(0);
}

/// One method call. `body` is already encoded with signature `sig`.
pub fn call(
    serial: u32,
    (path, dest, interface, member): (&str, &str, &str, &str),
    sig: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut fields = vec![];
    for (code, ty, value) in [
        (1u8, b'o', path),
        (6, b's', dest),
        (2, b's', interface),
        (3, b's', member),
        (8, b'g', sig),
    ] {
        if value.is_empty() {
            continue;
        }
        while !fields.len().is_multiple_of(8) {
            fields.push(0);
        }
        fields.extend([code, 1, ty, 0]);
        if ty == b'g' {
            fields.push(value.len() as u8);
            fields.extend(value.as_bytes());
            fields.push(0);
        } else {
            put_str(&mut fields, value);
        }
    }
    // Little-endian, a method call, do not start the destination, version 1.
    let mut m = vec![b'l', 1, 0x2, 1];
    m.extend((body.len() as u32).to_le_bytes());
    m.extend(serial.to_le_bytes());
    m.extend((fields.len() as u32).to_le_bytes());
    m.extend(fields);
    while !m.len().is_multiple_of(8) {
        m.push(0);
    }
    m.extend(body);
    m
}

/// A list of one string, as the body of a call: `["failed"]`.
pub fn one_string(s: &str) -> Vec<u8> {
    let mut item = vec![];
    put_str(&mut item, s);
    let mut b = (item.len() as u32).to_le_bytes().to_vec();
    b.extend(item);
    b
}

/// A message's type and the lengths of its header (padded) and body, from its
/// first 16 bytes.
pub fn frame(head: &[u8]) -> Option<(u8, usize, usize)> {
    if head.first() != Some(&b'l') {
        return None;
    }
    let u32_at =
        |at: usize| Some(u32::from_le_bytes(head.get(at..at + 4)?.try_into().ok()?) as usize);
    let (body, fields) = (u32_at(4)?, u32_at(12)?);
    // The protocol's own limits.
    if body > 1 << 27 || fields > 1 << 26 {
        return None;
    }
    Some((head[1], (16 + fields).next_multiple_of(8), body))
}

#[cfg(unix)]
struct DbusConn {
    stream: std::os::unix::net::UnixStream,
    reader: std::io::BufReader<std::os::unix::net::UnixStream>,
    bus: PathBuf,
    req_buf: Vec<u8>,
    reply_buf: Vec<u8>,
    serial: u32,
}

#[cfg(unix)]
impl DbusConn {
    /// Connects to ask systemd one thing, again and again: `member` with a
    /// list of one string.
    fn connect(bus: &std::path::Path, start: Instant, member: &str, arg: &str) -> Option<Self> {
        use std::io::{BufRead, BufReader, Read, Write};
        let stream = std::os::unix::net::UnixStream::connect(bus).ok()?;
        stream.set_write_timeout(Some(DEADLINE)).ok()?;
        let set_deadline = |s: &std::os::unix::net::UnixStream| -> Option<()> {
            let left = DEADLINE.checked_sub(start.elapsed())?;
            s.set_read_timeout(Some(left.max(Duration::from_millis(1))))
                .ok()
        };
        let uid = unsafe { libc::getuid() }.to_string();
        let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        let mut w = &stream;
        write!(w, "\0AUTH EXTERNAL {hex}\r\n").ok()?;
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        set_deadline(&stream)?;
        let mut line = Vec::with_capacity(64);
        let n = (&mut reader).take(513).read_until(b'\n', &mut line).ok()?;
        if n == 0 || line.len() > 512 || !line.ends_with(b"\r\n") || !line.starts_with(b"OK") {
            return None;
        }
        write!(w, "BEGIN\r\n").ok()?;
        let bus_at = "/org/freedesktop/DBus";
        let bus_name = "org.freedesktop.DBus";
        w.write_all(&call(1, (bus_at, bus_name, bus_name, "Hello"), "", &[]))
            .ok()?;
        let mut reply_buf = Vec::with_capacity(256);
        loop {
            let mut head = [0u8; 16];
            set_deadline(&stream)?;
            reader.read_exact(&mut head).ok()?;
            let (kind, header, body) = frame(&head)?;
            let need = header - 16 + body;
            reply_buf.resize(need, 0);
            set_deadline(&stream)?;
            reader.read_exact(&mut reply_buf).ok()?;
            match kind {
                2 => break,
                3 => return None,
                _ => continue,
            }
        }
        let req_buf = call(
            2,
            (
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1",
                "org.freedesktop.systemd1.Manager",
                member,
            ),
            "as",
            &one_string(arg),
        );
        Some(Self {
            stream,
            reader,
            bus: bus.to_path_buf(),
            req_buf,
            reply_buf,
            serial: 2,
        })
    }

    fn query(&mut self, start: Instant) -> Option<Vec<Listed>> {
        use std::io::{Read, Write};
        let left = DEADLINE.checked_sub(start.elapsed())?;
        self.stream
            .set_write_timeout(Some(left.max(Duration::from_millis(1))))
            .ok()?;
        self.stream
            .set_read_timeout(Some(left.max(Duration::from_millis(1))))
            .ok()?;
        let ser = self.serial;
        self.serial = self.serial.wrapping_add(1).max(2);
        self.req_buf[8..12].copy_from_slice(&ser.to_le_bytes());
        (&self.stream).write_all(&self.req_buf).ok()?;
        loop {
            let mut head = [0u8; 16];
            self.reader.read_exact(&mut head).ok()?;
            let (kind, header, body) = frame(&head)?;
            let need = header - 16 + body;
            self.reply_buf.resize(need, 0);
            self.reader.read_exact(&mut self.reply_buf).ok()?;
            if matches!(kind, 2 | 3) {
                let fields = &self.reply_buf[..header - 16];
                if reply_serial(fields) != Some(ser) {
                    continue;
                }
                return match kind {
                    2 => parse_units(&self.reply_buf[header - 16..]),
                    _ => None,
                };
            }
        }
    }
}

#[cfg(unix)]
fn reply_serial(fields: &[u8]) -> Option<u32> {
    let mut i = 0;
    while i + 4 <= fields.len() {
        let code = fields[i];
        let sig_len = fields[i + 1] as usize;
        i += 2;
        if i + sig_len + 1 > fields.len() {
            return None;
        }
        let sig = &fields[i..i + sig_len];
        i += sig_len + 1;
        match sig {
            b"u" => {
                i = i.next_multiple_of(4);
                let v = u32::from_le_bytes(fields.get(i..i + 4)?.try_into().ok()?);
                if code == 5 {
                    return Some(v);
                }
                i += 4;
            }
            b"s" | b"o" => {
                i = i.next_multiple_of(4);
                let n = u32::from_le_bytes(fields.get(i..i + 4)?.try_into().ok()?) as usize;
                i = i.checked_add(4 + n + 1)?;
            }
            b"g" => {
                let n = *fields.get(i)? as usize;
                i = i.checked_add(1 + n + 1)?;
            }
            b"y" => i = i.checked_add(1)?,
            b"t" | b"x" | b"d" => {
                i = i.next_multiple_of(8).checked_add(8)?;
            }
            _ => return None,
        }
        i = i.next_multiple_of(8);
    }
    None
}

#[cfg(unix)]
fn ask_conn(conn: &mut Option<DbusConn>, bus: &std::path::Path) -> Option<Vec<Listed>> {
    let start = Instant::now();
    if conn.as_ref().is_some_and(|c| c.bus != bus) {
        *conn = None;
    }
    if let Some(c) = conn.as_mut() {
        if let Some(res) = c.query(start) {
            return Some(res);
        }
        *conn = None;
    }
    let mut fresh = DbusConn::connect(bus, start, "ListUnitsFiltered", "failed")?;
    let res = fresh.query(start);
    if res.is_some() {
        *conn = Some(fresh);
    }
    res
}

#[cfg(not(unix))]
struct DbusConn;

#[cfg(not(unix))]
fn ask_conn(_conn: &mut Option<DbusConn>, _bus: &std::path::Path) -> Option<Vec<Listed>> {
    None
}

/// A system unit's load and active states, asked over a connection of its
/// own, so only from a helper thread.
#[cfg(unix)]
pub(crate) fn system_unit(name: &str) -> Option<Listed> {
    let start = Instant::now();
    let bus = std::path::Path::new("/run/dbus/system_bus_socket");
    DbusConn::connect(bus, start, "ListUnitsByNames", name)?
        .query(start)?
        .into_iter()
        .next()
}

#[cfg(not(unix))]
pub(crate) fn system_unit(_name: &str) -> Option<Listed> {
    None
}

/// Whether systemd was handed this unit at run time (`systemd-run`) rather
/// than from a file.
fn transient(dirs: &[PathBuf], name: &str) -> bool {
    name.ends_with(".scope") || dirs.iter().any(|d| d.join(name).exists())
}

fn ask_filtered(
    conn: &mut Option<DbusConn>,
    user: bool,
    bus: &std::path::Path,
    dir: PathBuf,
) -> Option<Vec<FailedUnit>> {
    let dirs = [dir];
    let list = ask_conn(conn, bus)?;
    Some(
        list.into_iter()
            .filter(|u| !transient(&dirs, &u.name))
            .map(|u| FailedUnit {
                name: u.name,
                about: u.about,
                user,
            })
            .collect(),
    )
}

fn round(
    system: &mut BusState,
    user: &mut BusState,
    sys_conn: &mut Option<DbusConn>,
    usr_conn: &mut Option<DbusConn>,
) -> UnitsReading {
    let sys_reply = ask_filtered(
        sys_conn,
        false,
        std::path::Path::new("/run/dbus/system_bus_socket"),
        PathBuf::from("/run/systemd/transient"),
    );
    let system_stale = apply_bus(system, sys_reply);
    let user_stale = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(r) => {
            let reply = ask_filtered(usr_conn, true, &r.join("bus"), r.join("systemd/transient"));
            apply_bus(user, reply)
        }
        None => {
            *usr_conn = None;
            user.units.clear();
            user.misses = 0;
            false
        }
    };
    let mut units = system.units.clone();
    units.extend(user.units.clone());
    units.sort_by(|a, b| (a.user, &a.name).cmp(&(b.user, &b.name)));
    UnitsReading {
        units,
        system_stale,
        user_stale,
        unwatched: system.misses >= UNWATCHED_MISSES || user.misses >= UNWATCHED_MISSES,
    }
}

/// Asks on a helper thread, every 10 s while the drawer is open (or a bus is
/// stale) and every minute otherwise.
#[derive(Default)]
pub struct Watcher {
    known: Arc<Mutex<UnitsReading>>,
    open: Arc<(Mutex<bool>, Condvar)>,
    last_open: bool,
    started: bool,
}

impl Watcher {
    pub fn sample(&mut self, open: bool) -> UnitsReading {
        if self.last_open != open {
            self.last_open = open;
            let (lock, cv) = &*self.open;
            let mut cur = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *cur != open {
                *cur = open;
                cv.notify_all();
            }
        }
        if !self.started && cfg!(target_os = "linux") {
            self.started = true;
            let (known, open) = (self.known.clone(), self.open.clone());
            std::thread::spawn(move || {
                let (mut sys, mut usr) = (BusState::default(), BusState::default());
                let (mut sys_conn, mut usr_conn) = (None, None);
                let (lock, cv) = &*open;
                loop {
                    let start = Instant::now();
                    let found = round(&mut sys, &mut usr, &mut sys_conn, &mut usr_conn);
                    let stale = found.system_stale || found.user_stale;
                    *known.lock().unwrap_or_else(|e| e.into_inner()) = found;
                    let mut is_open = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        let cur_open = *is_open;
                        let every = if cur_open || stale {
                            OPEN_EVERY
                        } else {
                            CLOSED_EVERY
                        };
                        let Some(left) = every.checked_sub(start.elapsed()) else {
                            break;
                        };
                        if left.is_zero() {
                            break;
                        }
                        is_open = cv
                            .wait_timeout_while(is_open, left, |v| *v == cur_open)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                }
            });
        }
        self.known.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reply to `ListUnitsFiltered(["failed"])` from systemd 262 with two
    /// failed user units.
    const REPLY: &[u8] = include_bytes!("../../testdata/dbus-failed-units.bin");

    #[test]
    fn reads_a_real_reply() {
        let units = parse_units(REPLY).unwrap();
        assert_eq!(units.len(), 2);
        assert_eq!(units[1].name, "xdg-document-portal.service");
        assert_eq!(units[0].name, "rh-test-fail.service");
        assert_eq!(units[0].about, "Roundhouse test unit");
        assert_eq!(
            (units[0].load.as_str(), units[0].active.as_str()),
            ("loaded", "failed")
        );
        // Nothing failed: an empty array.
        assert_eq!(parse_units(&[0, 0, 0, 0, 0, 0, 0, 0]), Some(vec![]));
        for n in 0..REPLY.len() {
            assert_eq!(parse_units(&REPLY[..n]), None, "{n}");
        }
    }

    #[test]
    fn frames_a_call() {
        let m = call(7, ("/p", "d.d", "i.i", "M"), "as", &one_string("failed"));
        let (kind, header, body) = frame(&m).unwrap();
        assert_eq!((kind, body), (1, one_string("failed").len()));
        assert_eq!(m.len(), header + body);
        assert!(m.len() > 16 && header % 8 == 0);
        assert_eq!(frame(b"B\x01"), None);
    }

    #[test]
    fn one_offs_are_not_services() {
        let dir = std::env::temp_dir().join(format!("rh-units-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run-r1.service"), "").unwrap();
        let dirs = [dir.clone()];
        assert!(transient(&dirs, "run-r1.service"));
        assert!(transient(&dirs, "app-x.scope"));
        assert!(!transient(&dirs, "nginx.service"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_dbus_ask_keeps_previous_units_and_marks_unwatched_after_three_misses() {
        let mut s = BusState::default();
        let failed = vec![FailedUnit {
            name: "nginx.service".into(),
            about: "web".into(),
            user: false,
        }];
        assert!(!apply_bus(&mut s, Some(failed.clone())));
        assert_eq!(s.units, failed);
        assert_eq!(s.misses, 0);

        // One timeout keeps previous failed units and marks stale, not yet unwatched.
        assert!(apply_bus(&mut s, None));
        assert_eq!(s.units, failed);
        assert_eq!(s.misses, 1);

        // Two more misses reach UNWATCHED_MISSES.
        assert!(apply_bus(&mut s, None));
        assert!(apply_bus(&mut s, None));
        assert!(s.misses >= UNWATCHED_MISSES);
        assert_eq!(s.units, failed);

        // Recovery clears misses and updates the list.
        assert!(!apply_bus(&mut s, Some(vec![])));
        assert_eq!(s.misses, 0);
        assert!(s.units.is_empty());
    }
}
