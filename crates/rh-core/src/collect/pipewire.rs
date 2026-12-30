//! PipeWire's profiler, read over PipeWire's own socket with no library and
//! no subprocess: the quantum, the DSP load and, above all, xruns (audio
//! dropouts).
//!
//! The native protocol is small enough to speak directly. Each message is a
//! 16-byte header (object id, opcode and size, sequence, fd count) and an SPA
//! POD. The client says hello, asks for the registry, binds the global whose
//! type is `PipeWire:Interface:Profiler`, and then receives one `profile`
//! event per batch of graph cycles.
//!
//! Binding the profiler turns profiling on in PipeWire's graph, which costs
//! it a little on every cycle, so the watcher connects only while someone
//! wants the numbers (the drawer is open, or a recording session is on) and
//! hangs up otherwise.

// The watcher only runs on Unix; elsewhere the protocol code sits unused.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use crate::model::AudioGraph;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// One decoded SPA POD.
#[derive(Debug, Clone, PartialEq)]
pub enum Pod {
    None,
    Bool(bool),
    Id(u32),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Str(String),
    Fraction(u32, u32),
    Struct(Vec<Pod>),
    Object {
        otype: u32,
        id: u32,
        props: Vec<(u32, Pod)>,
    },
    Other(u32),
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Decodes the POD at the start of `b` and returns it with the offset of the
/// next one (PODs are padded to 8 bytes).
pub fn decode(b: &[u8]) -> Option<(Pod, usize)> {
    let size = u32_at(b, 0)? as usize;
    let ty = u32_at(b, 4)?;
    let body = b.get(8..8 + size)?;
    let next = 8 + size.div_ceil(8) * 8;
    let n4 = || body.get(..4).and_then(|x| x.try_into().ok());
    let n8 = || body.get(..8).and_then(|x| x.try_into().ok());
    let pod = match ty {
        1 => Pod::None,
        2 => Pod::Bool(u32::from_le_bytes(n4()?) != 0),
        3 => Pod::Id(u32::from_le_bytes(n4()?)),
        4 => Pod::Int(i32::from_le_bytes(n4()?)),
        5 => Pod::Long(i64::from_le_bytes(n8()?)),
        6 => Pod::Float(f32::from_le_bytes(n4()?)),
        7 => Pod::Double(f64::from_le_bytes(n8()?)),
        8 => {
            let end = body.iter().position(|c| *c == 0).unwrap_or(body.len());
            Pod::Str(String::from_utf8_lossy(&body[..end]).into_owned())
        }
        11 => Pod::Fraction(u32_at(body, 0)?, u32_at(body, 4)?),
        14 => {
            let mut items = vec![];
            let mut at = 0;
            while at < body.len() {
                let (p, n) = decode(&body[at..])?;
                items.push(p);
                at += n;
            }
            Pod::Struct(items)
        }
        15 => {
            let (otype, id) = (u32_at(body, 0)?, u32_at(body, 4)?);
            let mut props = vec![];
            let mut at = 8;
            while at < body.len() {
                let key = u32_at(body, at)?;
                let (p, n) = decode(body.get(at + 8..)?)?;
                props.push((key, p));
                at += 8 + n;
            }
            Pod::Object { otype, id, props }
        }
        other => Pod::Other(other),
    };
    Some((pod, next))
}

fn pad(b: &mut Vec<u8>) {
    while !b.len().is_multiple_of(8) {
        b.push(0);
    }
}

fn enc_int(v: i32) -> Vec<u8> {
    let mut b = vec![];
    b.extend(4u32.to_le_bytes());
    b.extend(4u32.to_le_bytes());
    b.extend(v.to_le_bytes());
    pad(&mut b);
    b
}

fn enc_str(s: &str) -> Vec<u8> {
    let mut b = vec![];
    b.extend((s.len() as u32 + 1).to_le_bytes());
    b.extend(8u32.to_le_bytes());
    b.extend(s.as_bytes());
    b.push(0);
    pad(&mut b);
    b
}

fn enc_struct(items: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = items.concat();
    let mut b = vec![];
    b.extend((body.len() as u32).to_le_bytes());
    b.extend(14u32.to_le_bytes());
    b.extend(body);
    b
}

/// One native protocol message.
pub fn message(id: u32, opcode: u8, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![];
    b.extend(id.to_le_bytes());
    b.extend(((u32::from(opcode) << 24) | payload.len() as u32).to_le_bytes());
    b.extend(seq.to_le_bytes());
    b.extend(0u32.to_le_bytes());
    b.extend(payload);
    b
}

/// One graph cycle of one driver, from a profile event.
#[derive(Debug, Clone, PartialEq)]
pub struct Cycle {
    /// The driver node: the device the graph runs on.
    pub driver: String,
    /// Samples per cycle.
    pub quantum: i64,
    pub rate: u32,
    /// Share of the cycle spent processing (the fast average), 0-1.
    pub load: f32,
    /// The driver's running xrun count.
    pub xruns: i64,
}

const PROFILER_INFO: u32 = 0x10001;
const PROFILER_CLOCK: u32 = 0x10002;
const PROFILER_DRIVER_BLOCK: u32 = 0x10003;
const PROFILER_FOLLOWER_BLOCK: u32 = 0x20001;

/// Reads one POD header `(type, body, next_offset)` without allocating.
#[inline]
fn pod_raw(b: &[u8]) -> Option<(u32, &[u8], usize)> {
    let size = u32_at(b, 0)? as usize;
    let ty = u32_at(b, 4)?;
    let end = 8usize.checked_add(size)?;
    let body = b.get(8..end)?;
    let padded = size.checked_add(7)? & !7;
    let next = 8usize.checked_add(padded)?;
    Some((ty, body, next))
}

#[inline]
fn pod_int_raw(b: &[u8]) -> Option<(i64, usize)> {
    let (ty, body, next) = pod_raw(b)?;
    let val = match ty {
        4 => i64::from(i32::from_le_bytes(body.get(..4)?.try_into().ok()?)),
        5 => i64::from_le_bytes(body.get(..8)?.try_into().ok()?),
        _ => return None,
    };
    Some((val, next))
}

#[inline]
fn pod_float_raw(b: &[u8]) -> Option<(f32, usize)> {
    let (ty, body, next) = pod_raw(b)?;
    let val = match ty {
        6 => f32::from_le_bytes(body.get(..4)?.try_into().ok()?),
        7 => f64::from_le_bytes(body.get(..8)?.try_into().ok()?) as f32,
        _ => return None,
    };
    Some((val, next))
}

#[inline]
fn pod_fraction_den_raw(b: &[u8]) -> Option<(u32, usize)> {
    let (ty, body, next) = pod_raw(b)?;
    if ty != 11 {
        return None;
    }
    Some((u32_at(body, 4)?, next))
}

#[inline]
fn pod_str_raw(b: &[u8]) -> Option<(&[u8], usize)> {
    let (ty, body, next) = pod_raw(b)?;
    if ty != 8 {
        return None;
    }
    let end = body.iter().position(|c| *c == 0).unwrap_or(body.len());
    Some((&body[..end], next))
}

/// Validates and skips a POD subtree without decoding or allocating it.
#[inline]
fn skip_pod(b: &[u8]) -> Option<usize> {
    let (_, _, next) = pod_raw(b)?;
    Some(next)
}

fn scan_profiler_object(body: &[u8]) -> Option<Cycle> {
    if body.len() < 8 {
        return None;
    }
    let mut at = 8usize;
    let mut has_info = false;
    let mut has_clock = false;
    let mut load = 0.0f32;
    let mut xruns = 0i64;
    let mut rate = 0u32;
    let mut quantum = 0i64;
    let mut driver: &[u8] = &[];

    while at < body.len() {
        let key = u32_at(body, at)?;
        let prop_bytes = body.get(at + 8..)?;
        if key == PROFILER_FOLLOWER_BLOCK {
            let n = skip_pod(prop_bytes)?;
            at = at.checked_add(8)?.checked_add(n)?;
            continue;
        }
        let (ty, pbody, n) = pod_raw(prop_bytes)?;
        match key {
            PROFILER_INFO if ty == 14 => {
                has_info = true;
                let mut iat = 0usize;
                let mut idx = 0usize;
                while iat < pbody.len() && idx <= 4 {
                    let slice = &pbody[iat..];
                    match idx {
                        1 => {
                            if let Some((v, step)) = pod_float_raw(slice) {
                                load = v;
                                iat = iat.checked_add(step)?;
                            } else {
                                iat = iat.checked_add(skip_pod(slice)?)?;
                            }
                        }
                        4 => {
                            if let Some((v, step)) = pod_int_raw(slice) {
                                xruns = v;
                                iat = iat.checked_add(step)?;
                            } else {
                                iat = iat.checked_add(skip_pod(slice)?)?;
                            }
                        }
                        _ => {
                            iat = iat.checked_add(skip_pod(slice)?)?;
                        }
                    }
                    idx += 1;
                }
            }
            PROFILER_CLOCK if ty == 14 => {
                has_clock = true;
                let mut iat = 0usize;
                let mut idx = 0usize;
                while iat < pbody.len() && idx <= 6 {
                    let slice = &pbody[iat..];
                    match idx {
                        4 => {
                            if let Some((v, step)) = pod_fraction_den_raw(slice) {
                                rate = v;
                                iat = iat.checked_add(step)?;
                            } else {
                                iat = iat.checked_add(skip_pod(slice)?)?;
                            }
                        }
                        6 => {
                            if let Some((v, step)) = pod_int_raw(slice) {
                                quantum = v;
                                iat = iat.checked_add(step)?;
                            } else {
                                iat = iat.checked_add(skip_pod(slice)?)?;
                            }
                        }
                        _ => {
                            iat = iat.checked_add(skip_pod(slice)?)?;
                        }
                    }
                    idx += 1;
                }
            }
            PROFILER_DRIVER_BLOCK if ty == 14 => {
                let mut iat = 0usize;
                let mut idx = 0usize;
                while iat < pbody.len() && idx <= 1 {
                    let slice = &pbody[iat..];
                    if idx == 1 {
                        if let Some((s, step)) = pod_str_raw(slice) {
                            driver = s;
                            iat = iat.checked_add(step)?;
                        } else {
                            iat = iat.checked_add(skip_pod(slice)?)?;
                        }
                    } else {
                        iat = iat.checked_add(skip_pod(slice)?)?;
                    }
                    idx += 1;
                }
            }
            _ => {}
        }
        at = at.checked_add(8)?.checked_add(n)?;
    }

    if !(has_info && has_clock) {
        return None;
    }
    Some(Cycle {
        driver: String::from_utf8_lossy(driver).into_owned(),
        quantum,
        rate,
        load,
        xruns,
    })
}

/// Zero-alloc scanner for PipeWire profile events, skipping follower blocks
/// (`0x20001`) and unused properties directly from the wire buffer.
pub fn scan_profile(payload: &[u8], out: &mut Vec<Cycle>) {
    let Some((14, outer_body, _)) = pod_raw(payload) else {
        return;
    };
    let mut at = 0usize;
    while at < outer_body.len() {
        let Some((ty, body, step)) = pod_raw(&outer_body[at..]) else {
            return;
        };
        if ty == 14 {
            let mut inner = 0usize;
            while inner < body.len() {
                let Some((ity, ibody, istep)) = pod_raw(&body[inner..]) else {
                    break;
                };
                if ity == 15 {
                    if let Some(c) = scan_profiler_object(ibody) {
                        out.push(c);
                    }
                }
                let Some(next) = inner.checked_add(istep) else {
                    break;
                };
                inner = next;
            }
        } else if ty == 15 {
            if let Some(c) = scan_profiler_object(body) {
                out.push(c);
            }
        }
        let Some(next) = at.checked_add(step) else {
            return;
        };
        at = next;
    }
}

/// Pulls the cycles out of a profile event's payload: a struct holding a
/// struct of profiler objects, one per driver cycle.
pub fn parse_profile(payload: &[u8]) -> Vec<Cycle> {
    let mut out = vec![];
    scan_profile(payload, &mut out);
    out
}

struct DriverState {
    xruns: i64,
    quantum: i64,
    rate: u32,
    load: f32,
}

#[derive(Default)]
struct Tally {
    drivers: HashMap<String, DriverState>,
    recent: VecDeque<(Instant, u32)>,
    at: Option<Instant>,
}

impl Tally {
    fn add(&mut self, c: Cycle, now: Instant) {
        if let Some(st) = self.drivers.get_mut(&c.driver) {
            if c.xruns > st.xruns {
                self.recent.push_back((now, (c.xruns - st.xruns) as u32));
            }
            st.xruns = c.xruns;
            st.quantum = c.quantum;
            st.rate = c.rate;
            st.load = c.load;
        } else {
            self.drivers.insert(
                c.driver,
                DriverState {
                    xruns: c.xruns,
                    quantum: c.quantum,
                    rate: c.rate,
                    load: c.load,
                },
            );
        }
        self.at = Some(now);
    }

    fn graph(&mut self, now: Instant) -> Option<AudioGraph> {
        while self
            .recent
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(60))
        {
            self.recent.pop_front();
        }
        // Nothing heard for a while: the graph is idle or we are gone.
        if self
            .at
            .is_none_or(|t| now.duration_since(t) > Duration::from_secs(5))
        {
            return None;
        }
        let (driver, busiest) = self
            .drivers
            .iter()
            .max_by(|a, b| a.1.load.total_cmp(&b.1.load))?;
        Some(AudioGraph {
            driver: driver.clone(),
            quantum: busiest.quantum,
            rate: busiest.rate,
            load: busiest.load * 100.0,
            xruns_minute: self.recent.iter().map(|(_, n)| n).sum(),
        })
    }
}

type WantFlag = (Mutex<bool>, Condvar, AtomicBool);

/// Watches PipeWire on a helper thread while `want` is set.
pub struct Watcher {
    want: Arc<WantFlag>,
    tally: Arc<Mutex<Tally>>,
    /// Connected, with the profiler bound: an xrun would be heard.
    bound: Arc<AtomicBool>,
    started: bool,
}

impl Default for Watcher {
    fn default() -> Self {
        Watcher {
            want: Arc::new((Mutex::new(false), Condvar::new(), AtomicBool::new(false))),
            tally: Arc::new(Mutex::new(Tally::default())),
            bound: Arc::new(AtomicBool::new(false)),
            started: false,
        }
    }
}

impl Watcher {
    /// Sets whether the numbers are wanted and returns the latest ones.
    pub fn sample(&mut self, want: bool) -> Option<AudioGraph> {
        if self.want.2.load(AtomicOrdering::Acquire) != want {
            let (lock, cv, flag) = &*self.want;
            let mut cur = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *cur != want {
                *cur = want;
                flag.store(want, AtomicOrdering::Release);
                cv.notify_all();
            }
        }
        if want && !self.started {
            self.started = true;
            let (w, t, b) = (self.want.clone(), self.tally.clone(), self.bound.clone());
            std::thread::spawn(move || watch(w, t, b));
        }
        if !want {
            return None;
        }
        locked(&self.tally).graph(Instant::now())
    }

    /// Whether PipeWire would tell us of a dropout. An idle graph has no
    /// numbers to give and is still watched.
    pub fn watching(&self) -> bool {
        self.bound.load(AtomicOrdering::Acquire)
    }
}

/// The tally, even if a watcher panicked while holding it: PipeWire is one
/// line in the drawer, and losing it must not take the sampler with it.
fn locked(t: &Mutex<Tally>) -> std::sync::MutexGuard<'_, Tally> {
    t.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
fn socket_path() -> Option<std::path::PathBuf> {
    let dir =
        std::env::var_os("PIPEWIRE_RUNTIME_DIR").or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))?;
    let name = std::env::var("PIPEWIRE_REMOTE").unwrap_or_else(|_| "pipewire-0".into());
    Some(std::path::PathBuf::from(dir).join(name))
}

/// Connects while wanted, reconnects after a failure (a panic counts as
/// one), and parks cleanly when no longer wanted.
#[cfg(unix)]
fn watch(want: Arc<WantFlag>, tally: Arc<Mutex<Tally>>, bound: Arc<AtomicBool>) {
    let (lock, cv, _) = &*want;
    loop {
        {
            let w = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _w = cv.wait_while(w, |v| !*v).unwrap_or_else(|e| e.into_inner());
        }
        let _ = std::panic::catch_unwind(|| session(&want, &tally, &bound));
        bound.store(false, AtomicOrdering::Release);
        *locked(&tally) = Tally::default();
        let w = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = cv
            .wait_timeout_while(w, Duration::from_secs(2), |v| *v)
            .unwrap_or_else(|e| e.into_inner());
    }
}

#[cfg(not(unix))]
fn watch(_want: Arc<WantFlag>, _tally: Arc<Mutex<Tally>>, _bound: Arc<AtomicBool>) {}

#[cfg(unix)]
#[inline]
fn wanted(want: &WantFlag) -> bool {
    want.2.load(AtomicOrdering::Acquire)
}

const CORE: u32 = 0;
const CLIENT: u32 = 1;
const REGISTRY: u32 = 2;
const PROFILER: u32 = 3;
const PROFILER_TYPE: &str = "PipeWire:Interface:Profiler";

#[cfg(unix)]
fn session(want: &WantFlag, tally: &Mutex<Tally>, heard: &AtomicBool) -> Option<()> {
    let mut s = std::os::unix::net::UnixStream::connect(socket_path()?).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(1))).ok()?;
    let mut seq = 0u32;
    let mut send = |s: &mut std::os::unix::net::UnixStream, id: u32, op: u8, payload: Vec<u8>| {
        seq += 1;
        s.write_all(&message(id, op, seq, &payload)).ok()
    };
    // Core.Hello(version 4), Client.UpdateProperties, Core.GetRegistry.
    send(&mut s, CORE, 1, enc_struct(&[enc_int(4)]))?;
    let props = enc_struct(&[
        enc_int(1),
        enc_str("application.name"),
        enc_str("roundhouse"),
    ]);
    send(&mut s, CLIENT, 2, enc_struct(&[props]))?;
    send(
        &mut s,
        CORE,
        5,
        enc_struct(&[enc_int(3), enc_int(REGISTRY as i32)]),
    )?;

    let mut buf: Vec<u8> = vec![0u8; 64 * 1024];
    let mut pos = 0usize;
    let mut len = 0usize;
    let mut cycles: Vec<Cycle> = Vec::with_capacity(4);
    let mut bound = false;
    while wanted(want) {
        if pos > 0 && (pos >= buf.len() / 2 || len == buf.len()) {
            buf.copy_within(pos..len, 0);
            len -= pos;
            pos = 0;
        }
        if len == buf.len() {
            if buf.len() >= 4 * 1024 * 1024 {
                return None;
            }
            buf.resize(buf.len() * 2, 0);
        }
        let n = match s.read(&mut buf[len..]) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(_) => return None,
        };
        len += n;
        let now = Instant::now();
        cycles.clear();
        while let (Some(id), Some(opsize)) = (u32_at(&buf[pos..len], 0), u32_at(&buf[pos..len], 4))
        {
            let size = (opsize & 0x00ff_ffff) as usize;
            let frame_len = match 16usize.checked_add(size) {
                Some(f) if pos + f <= len => f,
                _ => break,
            };
            let op = (opsize >> 24) as u8;
            let payload = &buf[pos + 16..pos + frame_len];
            pos += frame_len;
            match (id, op) {
                // Registry.Global: bind the profiler.
                (REGISTRY, 0) if !bound => {
                    let Some((Pod::Struct(g), _)) = decode(payload) else {
                        continue;
                    };
                    if let (Some(Pod::Int(gid)), Some(Pod::Str(ty))) = (g.first(), g.get(2)) {
                        if ty == PROFILER_TYPE {
                            bound = true;
                            send(
                                &mut s,
                                REGISTRY,
                                1,
                                enc_struct(&[
                                    enc_int(*gid),
                                    enc_str(PROFILER_TYPE),
                                    enc_int(3),
                                    enc_int(PROFILER as i32),
                                ]),
                            )?;
                            heard.store(true, AtomicOrdering::Release);
                        }
                    }
                }
                (PROFILER, 0) => {
                    scan_profile(payload, &mut cycles);
                }
                // Core.Ping: answer with Pong(id, seq) or be dropped.
                (CORE, 2) => {
                    if let Some((Pod::Struct(p), _)) = decode(payload) {
                        if let (Some(Pod::Int(a)), Some(Pod::Int(b))) = (p.first(), p.get(1)) {
                            send(&mut s, CORE, 3, enc_struct(&[enc_int(*a), enc_int(*b)]))?;
                        }
                    }
                }
                // Core.Error on the core itself: give up.
                (CORE, 3) => {
                    if let Some((Pod::Struct(p), _)) = decode(payload) {
                        if matches!(p.first(), Some(Pod::Int(0))) {
                            return None;
                        }
                    }
                }
                _ => {}
            }
        }
        if pos == len {
            pos = 0;
            len = 0;
        }
        if !cycles.is_empty() {
            let mut t = locked(tally);
            for c in cycles.drain(..) {
                t.add(c, now);
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // One profile event from PipeWire 1.6 on a desktop: a null sink driving
    // the graph at 512 samples and 48 kHz, with a game as its follower.
    const PROFILE: &[u8] = include_bytes!("../../testdata/pipewire-profile.bin");

    /// Any prefix of a real event, and an object whose last property is cut
    /// off after its key, decode to nothing rather than panic.
    #[test]
    fn truncated_pods_do_not_panic() {
        for n in 0..PROFILE.len() {
            parse_profile(&PROFILE[..n]);
        }
        let mut b = vec![];
        b.extend(12u32.to_le_bytes());
        b.extend(15u32.to_le_bytes());
        b.extend([0u8; 12]);
        assert_eq!(decode(&b), None);
        // Sizes that lie about what follows.
        for at in (0..PROFILE.len() - 4).step_by(4) {
            let mut p = PROFILE.to_vec();
            p[at..at + 4].copy_from_slice(&12u32.to_le_bytes());
            parse_profile(&p);
            p[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            parse_profile(&p);
        }
    }

    #[test]
    fn reads_a_real_profile() {
        let c = parse_profile(PROFILE);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].driver, "agents_mute");
        assert_eq!((c[0].quantum, c[0].rate), (512, 48000));
        assert_eq!(c[0].xruns, 0);
        assert!(c[0].load > 0.0 && c[0].load < 0.01);
    }

    #[test]
    fn encodes_what_it_decodes() {
        let s = enc_struct(&[enc_int(7), enc_str("roundhouse")]);
        let (p, n) = decode(&s).unwrap();
        assert_eq!(n, s.len());
        assert_eq!(
            p,
            Pod::Struct(vec![Pod::Int(7), Pod::Str("roundhouse".into())])
        );
        let m = message(2, 1, 9, &s);
        assert_eq!(u32_at(&m, 4), Some((1 << 24) | s.len() as u32));
        assert!(decode(&[1, 0, 0]).is_none());
    }

    #[test]
    fn counts_xruns_over_a_minute() {
        let mut t = Tally::default();
        let start = Instant::now();
        let cycle = |x: i64| Cycle {
            driver: "alsa_output.usb".into(),
            quantum: 256,
            rate: 48000,
            load: 0.2,
            xruns: x,
        };
        t.add(cycle(4), start);
        t.add(cycle(4), start + Duration::from_secs(1));
        t.add(cycle(7), start + Duration::from_secs(2));
        let g = t.graph(start + Duration::from_secs(3)).unwrap();
        assert_eq!(g.xruns_minute, 3);
        assert_eq!(g.quantum, 256);
        assert!((g.load - 20.0).abs() < 1e-4);
        t.add(cycle(7), start + Duration::from_secs(70));
        assert_eq!(
            t.graph(start + Duration::from_secs(70))
                .unwrap()
                .xruns_minute,
            0
        );
        // Silence for more than 5 s: no graph to report.
        assert!(t.graph(start + Duration::from_secs(80)).is_none());
    }
}
