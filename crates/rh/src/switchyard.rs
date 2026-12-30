//! Watches linked Switchyard peers over `yard.sock` and proxies on-demand
//! read-only Roundhouse calls and live snapshot streams over Switchyard's
//! existing read-only `yard link`.

use anyhow::{anyhow, Result};
use rh_core::config::Config;
use rh_core::model::RemoteHost;
use rh_core::protocol::{Reply, Request};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;
use std::time::Duration;

/// Resolves the local Switchyard socket path (`yard.sock`).
#[cfg_attr(not(unix), allow(dead_code))]
pub fn socket_path(cfg: &Config) -> Option<PathBuf> {
    if let Some(s) = cfg
        .remote
        .switchyard_socket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(rh_core::paths::expand(s));
    }
    #[cfg(unix)]
    {
        if let Some(dir) = std::env::var_os("SWITCHYARD_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir).join("yard.sock"));
        }
        // Isolated test daemons never connect to the desktop's real yard.sock.
        if std::env::var_os("ROUNDHOUSE_RUNTIME_DIR").is_none_or(|d| d.is_empty()) {
            if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
                return Some(PathBuf::from(dir).join("switchyard").join("yard.sock"));
            }
        }
    }
    None
}

/// Merges manual TCP hosts (`remote.hosts`) with discovered Switchyard peers.
/// Manual TCP entries win when both share the same name.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn merge_remotes(tcp: &[RemoteHost], yard: &[RemoteHost]) -> Vec<RemoteHost> {
    let mut out = tcp.to_vec();
    for h in yard {
        if !out.iter().any(|existing| existing.name == h.name) {
            out.push(h.clone());
        }
    }
    out
}

/// Minimal typed envelope for Switchyard's `snapshot` stream event so
/// `serde_json` skips all unrelated fields without building a DOM tree.
#[cfg(test)]
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct FleetEvent {
    pub event: Option<String>,
    pub peers: Vec<FleetPeer>,
}

/// Minimal typed peer entry inside `FleetEvent.peers`.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct FleetPeer {
    pub name: Option<String>,
    pub host: String,
    pub state: String,
    pub reason: String,
    pub health: Option<Box<serde_json::value::RawValue>>,
}

type SanitizedView = (
    String,
    rh_core::model::Level,
    Vec<rh_core::model::Reason>,
    bool,
    bool,
);

/// Peer decoded and sanitized off `Mutex<State>`, ready to merge against the
/// previous peer list under the lock.
#[cfg_attr(not(unix), allow(dead_code))]
pub struct DecodedPeer {
    name: String,
    addr: String,
    state: String,
    detail: String,
    view: Option<SanitizedView>,
}

/// Decodes and sanitizes each Switchyard peer's optional raw `health` payload
/// without holding any mutex.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn decode_peers(peers: Vec<FleetPeer>) -> Vec<DecodedPeer> {
    peers
        .into_iter()
        .filter_map(|p| {
            let name = p.name?.trim().to_string();
            if name.is_empty() {
                return None;
            }
            let view = p
                .health
                .as_deref()
                .map(serde_json::value::RawValue::get)
                .filter(|raw| *raw != "null")
                .and_then(|raw| serde_json::from_str::<rh_core::remote::View>(raw).ok())
                .map(rh_core::remote::sanitize_view);
            Some(DecodedPeer {
                name,
                addr: p.host,
                state: p.state,
                detail: rh_core::printable(&p.reason),
                view,
            })
        })
        .collect()
}

/// When each peer was first listed, in seconds that never step.
pub type FirstSeen = std::collections::HashMap<String, f64>;

/// Folds already-decoded Switchyard peers with `prev` (preserving cached view
/// metadata when a peer temporarily omits `health`). One that is not up and
/// has never answered is overdue after the same grace as `remote.hosts`,
/// unless it is in `sleeps` (`remote.switchyard_sleeps`). One that is up with
/// no lamp only has no Roundhouse.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn merge_decoded_peers(
    peers: Vec<DecodedPeer>,
    prev: &[RemoteHost],
    sleeps: &[String],
    first_seen: &mut FirstSeen,
    mono: f64,
) -> Vec<RemoteHost> {
    first_seen.retain(|n, _| peers.iter().any(|p| p.name == *n));
    peers
        .into_iter()
        .map(|p| {
            let since = *first_seen.entry(p.name.clone()).or_insert(mono);
            let sleeps = sleeps.contains(&p.name);
            let before = prev.iter().find(|h| h.name == p.name);
            let has_health = p.view.is_some();
            let up = p.state == "up";
            let ever = has_health || before.is_some_and(|b| b.ever);
            let (hostname, level, reasons, blind, session) = match p.view {
                Some(v) => v,
                None => match before {
                    Some(b) => (
                        b.hostname.clone(),
                        b.level,
                        b.reasons.clone(),
                        b.blind,
                        b.session,
                    ),
                    None => (
                        String::new(),
                        rh_core::model::Level::Calm,
                        vec![],
                        false,
                        false,
                    ),
                },
            };
            RemoteHost {
                name: p.name,
                addr: p.addr,
                online: up && has_health,
                misses: 0,
                sleeps,
                ever,
                auth_failed: false,
                overdue: !ever
                    && !up
                    && !sleeps
                    && mono - since >= rh_core::remote::NEVER_ANSWERED_GRACE,
                unseen: false,
                blind,
                // A peer whose daemon stops sampling exits and drops its
                // health, and Switchyard sends nothing when only a clock
                // moved, so an old `now` says nothing here.
                stale: false,
                hostname,
                level,
                reasons,
                session,
                source: "switchyard".into(),
                inspectable: up && has_health,
                state: p.state,
                detail: p.detail,
            }
        })
        .collect()
}

/// The peers as they stand once Switchyard stops answering: still there, with
/// what they last said, but with nothing to say how they are now.
#[cfg_attr(not(unix), allow(dead_code))]
pub fn unseen(peers: &[RemoteHost]) -> Vec<RemoteHost> {
    peers
        .iter()
        .map(|h| RemoteHost {
            online: false,
            unseen: true,
            inspectable: false,
            ..h.clone()
        })
        .collect()
}

/// Decodes one line from `yard.sock` and returns the parsed peers only when
/// `event == "snapshot"`.
#[cfg(test)]
pub fn parse_fleet_line(line: &str, prev: &[RemoteHost]) -> Option<Vec<RemoteHost>> {
    let ev: FleetEvent = serde_json::from_str(line).ok()?;
    if ev.event.as_deref() != Some("snapshot") {
        return None;
    }
    Some(merge_decoded_peers(
        decode_peers(ev.peers),
        prev,
        &[],
        &mut FirstSeen::default(),
        0.0,
    ))
}

/// Cancellation handle for an active `peer_rh_watch` stream.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Clone, Default)]
pub struct FocusHandle {
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    stream: Arc<Mutex<Option<std::os::unix::net::UnixStream>>>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl FocusHandle {
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        if let Ok(mut slot) = self.stream.lock() {
            if let Some(s) = slot.take() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

#[cfg(unix)]
pub mod imp {
    use super::*;
    use crate::daemon::{broadcast, broadcast_event, event_frame, Shared};
    use rh_core::protocol::Event;
    use serde_json::value::RawValue;
    use std::borrow::Cow;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;

    const MAX_LINE: u64 = 4 * 1024 * 1024;
    const SHRINK_AT: usize = 256 * 1024;
    const KEEP_CAP: usize = 64 * 1024;

    fn read_line_capped_bytes<R: BufRead>(
        reader: &mut R,
        buf: &mut Vec<u8>,
    ) -> std::io::Result<usize> {
        let left = (MAX_LINE + 1).saturating_sub(buf.len() as u64);
        let n = reader.by_ref().take(left).read_until(b'\n', buf)?;
        if buf.len() as u64 > MAX_LINE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "line exceeded cap",
            ));
        }
        Ok(n)
    }

    #[derive(serde::Deserialize)]
    struct FleetEventRaw<'a> {
        #[serde(borrow, default)]
        event: Option<Cow<'a, str>>,
        #[serde(borrow, default)]
        peers: Option<&'a RawValue>,
        /// `false` in a reply that refuses what was asked.
        #[serde(default)]
        ok: Option<bool>,
    }

    const PEERS: &[u8] = b"{\"cmd\":\"subscribe\",\"kind\":\"peers\"}\n";
    const SNAPSHOT: &[u8] = b"{\"cmd\":\"subscribe\",\"kind\":\"snapshot\"}\n";
    /// A `peers` subscription repeats itself at least every 30 s, so this long
    /// without a line means Switchyard hangs.
    const SILENT: Duration = Duration::from_secs(100);

    #[derive(serde::Serialize)]
    struct CallPeerReq<'a> {
        cmd: &'static str,
        peer: &'a str,
        req: &'a Request,
    }

    #[derive(serde::Deserialize)]
    struct CallPeerReply<'a> {
        #[serde(default)]
        ok: bool,
        #[serde(borrow, default)]
        error: Option<Cow<'a, str>>,
        #[serde(borrow, default)]
        rh: Option<&'a RawValue>,
    }

    #[derive(serde::Deserialize)]
    struct WatchFirstReply<'a> {
        #[serde(default)]
        ok: bool,
        #[serde(borrow, default)]
        error: Option<Cow<'a, str>>,
    }

    #[derive(serde::Deserialize)]
    struct WatchEventRaw<'a> {
        #[serde(borrow, default)]
        event: Option<Cow<'a, str>>,
        #[serde(borrow, default)]
        snap: Option<&'a RawValue>,
    }

    #[derive(serde::Serialize)]
    struct RemoteSnapshotRaw<'a> {
        event: &'static str,
        host: &'a str,
        snapshot: &'a RawValue,
    }

    /// Watches `yard.sock` quietly and folds peers into `st.yard_remotes` /
    /// `st.remotes`. Asks for `kind: "peers"`, only the peers; a Switchyard
    /// before 0.17 refuses that, and gets asked for whole snapshots instead.
    pub fn watch_fleet(shared: Shared) {
        let lock = &shared.state;
        let cv = &shared.sampler_cv;
        let cfg_cv = &shared.cfg_cv;
        let started = std::time::Instant::now();
        let mut first_seen = FirstSeen::default();
        loop {
            let (enabled, sock, mut cfg_gen) = {
                let st = lock.lock().unwrap();
                (
                    st.cfg.remote.switchyard,
                    socket_path(&st.cfg),
                    shared.cfg_gen.load(Ordering::Acquire),
                )
            };
            let Some(path) = sock.filter(|_| enabled) else {
                clear_yard(&shared);
                let st = lock.lock().unwrap();
                drop(
                    cfg_cv
                        .wait_while(st, |_| shared.cfg_gen.load(Ordering::Acquire) == cfg_gen)
                        .unwrap(),
                );
                continue;
            };
            let stream = UnixStream::connect(&path).and_then(|mut s| {
                s.set_write_timeout(Some(Duration::from_secs(5)))?;
                s.set_read_timeout(Some(Duration::from_secs(5)))?;
                s.write_all(PEERS)?;
                Ok(s)
            });
            let stream = match stream {
                Ok(s) => s,
                Err(_) => {
                    lose_yard(&shared);
                    let st = lock.lock().unwrap();
                    let _ = cfg_cv.wait_timeout_while(st, Duration::from_secs(10), |_| {
                        shared.cfg_gen.load(Ordering::Acquire) == cfg_gen
                    });
                    continue;
                }
            };
            let mut reader = BufReader::new(stream);
            let mut raw = Vec::new();
            let mut only_peers = true;
            let mut heard = std::time::Instant::now();
            loop {
                let cur_gen = shared.cfg_gen.load(Ordering::Acquire);
                if cur_gen != cfg_gen {
                    cfg_gen = cur_gen;
                    let (still_on, cur_path) = {
                        let st = lock.lock().unwrap();
                        (st.cfg.remote.switchyard, socket_path(&st.cfg))
                    };
                    if !still_on || cur_path.as_ref() != Some(&path) {
                        break;
                    }
                }
                match read_line_capped_bytes(&mut reader, &mut raw) {
                    Ok(0) => {
                        raw.clear();
                        lose_yard(&shared);
                        let st = lock.lock().unwrap();
                        let _ = cfg_cv.wait_timeout_while(st, Duration::from_secs(5), |_| {
                            shared.cfg_gen.load(Ordering::Acquire) == cfg_gen
                        });
                        break;
                    }
                    Ok(_) => {
                        if !raw.ends_with(b"\n") {
                            continue;
                        }
                        heard = std::time::Instant::now();
                        let ev = std::str::from_utf8(&raw)
                            .ok()
                            .and_then(|line| serde_json::from_str::<FleetEventRaw>(line).ok());
                        let refused =
                            only_peers && ev.as_ref().is_some_and(|e| e.ok == Some(false));
                        let peers = ev
                            .filter(|e| matches!(e.event.as_deref(), Some("peers" | "snapshot")))
                            .and_then(|e| match e.peers {
                                Some(p) => serde_json::from_str::<Option<Vec<FleetPeer>>>(p.get())
                                    .ok()
                                    .map(Option::unwrap_or_default),
                                None => Some(vec![]),
                            });
                        raw.clear();
                        if raw.capacity() > SHRINK_AT {
                            raw.shrink_to(KEEP_CAP);
                        }
                        if refused {
                            only_peers = false;
                            if reader.get_mut().write_all(SNAPSHOT).is_err() {
                                lose_yard(&shared);
                                break;
                            }
                        }
                        let Some(peers) = peers else {
                            continue;
                        };
                        let decoded = decode_peers(peers);
                        let mut st = lock.lock().unwrap();
                        if shared.cfg_gen.load(Ordering::Acquire) != cfg_gen {
                            break;
                        }
                        let open = st.active();
                        let next: Arc<[RemoteHost]> = merge_decoded_peers(
                            decoded,
                            &st.yard_remotes,
                            &st.cfg.remote.switchyard_sleeps,
                            &mut first_seen,
                            started.elapsed().as_secs_f64(),
                        )
                        .into();
                        let changed = crate::daemon::remotes_changed(&st.yard_remotes, &next, open);
                        st.yard_remotes = next;
                        let merged: Arc<[RemoteHost]> =
                            merge_remotes(&st.tcp_remotes, &st.yard_remotes).into();
                        let merged_changed =
                            crate::daemon::remotes_changed(&st.remotes, &merged, open);
                        st.remotes = merged;
                        if changed || merged_changed {
                            st.wake = true;
                            cv.notify_all();
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        if only_peers && heard.elapsed() >= SILENT {
                            lose_yard(&shared);
                            break;
                        }
                        continue;
                    }
                    Err(_) => {
                        raw.clear();
                        lose_yard(&shared);
                        let st = lock.lock().unwrap();
                        let _ = cfg_cv.wait_timeout_while(st, Duration::from_secs(5), |_| {
                            shared.cfg_gen.load(Ordering::Acquire) == cfg_gen
                        });
                        break;
                    }
                }
            }
        }
    }

    /// Switchyard went away (an upgrade, or for good). Its peers did not, so
    /// they stay, marked as not seen.
    fn lose_yard(shared: &Shared) {
        let mut st = shared.state.lock().unwrap();
        if st.yard_remotes.iter().any(|h| !h.unseen) {
            st.yard_remotes = unseen(&st.yard_remotes).into();
            st.remotes = merge_remotes(&st.tcp_remotes, &st.yard_remotes).into();
            st.wake = true;
            shared.sampler_cv.notify_all();
        }
    }

    fn clear_yard(shared: &Shared) {
        let mut st = shared.state.lock().unwrap();
        if !st.yard_remotes.is_empty() {
            st.yard_remotes = Arc::from([]);
            st.remotes = merge_remotes(&st.tcp_remotes, &st.yard_remotes).into();
            st.wake = true;
            shared.sampler_cv.notify_all();
        }
    }

    /// Sends one read-only Roundhouse request to `peer` through Switchyard.
    pub fn call_peer(
        sock: &std::path::Path,
        peer: &str,
        req: &Request,
        timeout: Duration,
    ) -> Result<Reply> {
        let mut s = UnixStream::connect(sock)
            .map_err(|e| anyhow!("cannot reach Switchyard at {}: {e}", sock.display()))?;
        s.set_read_timeout(Some(timeout))?;
        s.set_write_timeout(Some(timeout))?;
        let mut line = serde_json::to_vec(&CallPeerReq {
            cmd: "peer_rh_call",
            peer,
            req,
        })?;
        line.push(b'\n');
        s.write_all(&line)?;
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out)?;
        if out.trim().is_empty() {
            return Err(anyhow!("Switchyard closed the connection without replying"));
        }
        let outer: CallPeerReply =
            serde_json::from_str(&out).map_err(|e| anyhow!("bad reply from Switchyard: {e}"))?;
        if !outer.ok {
            let msg = outer.error.as_deref().unwrap_or("remote request failed");
            return Err(anyhow!("{msg}"));
        }
        let rh_raw = outer
            .rh
            .ok_or_else(|| anyhow!("Switchyard returned no Roundhouse payload"))?;
        serde_json::from_str::<Reply>(rh_raw.get())
            .map_err(|e| anyhow!("bad Roundhouse reply from {peer}: {e}"))
    }

    /// Streams live snapshots from `peer` via `peer_rh_watch` until cancelled
    /// or the link drops.
    pub fn watch_peer(sock: PathBuf, peer: String, handle: FocusHandle, shared: Shared) {
        let emit_status = |online: bool, error: Option<String>| {
            if handle.is_cancelled() {
                return;
            }
            let mut st = shared.state.lock().unwrap();
            if st.focus.as_deref() == Some(peer.as_str()) {
                broadcast_event(
                    &mut st.boards,
                    &Event::RemoteStatus {
                        host: peer.clone(),
                        online,
                        error,
                    },
                );
            }
        };
        let mut s = match UnixStream::connect(&sock) {
            Ok(s) => s,
            Err(e) => {
                emit_status(false, Some(format!("cannot reach Switchyard: {e}")));
                return;
            }
        };
        let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
        #[derive(serde::Serialize)]
        struct WatchReq<'a> {
            cmd: &'static str,
            peer: &'a str,
        }
        let mut req = match serde_json::to_vec(&WatchReq {
            cmd: "peer_rh_watch",
            peer: &peer,
        }) {
            Ok(r) => r,
            Err(_) => return,
        };
        req.push(b'\n');
        if s.write_all(&req).is_err() {
            emit_status(false, Some("failed sending watch request".into()));
            return;
        }
        let Ok(read_half) = s.try_clone() else {
            emit_status(false, Some("failed cloning socket".into()));
            return;
        };
        if let Ok(mut slot) = handle.stream.lock() {
            if handle.is_cancelled() {
                let _ = s.shutdown(std::net::Shutdown::Both);
                return;
            }
            *slot = Some(s);
        }
        let mut reader = BufReader::new(read_half);
        let mut raw = Vec::with_capacity(256);
        // First line is Reply::ok() or Reply::err().
        match read_line_capped_bytes(&mut reader, &mut raw) {
            Ok(n) if n > 0 => {
                let parsed = std::str::from_utf8(&raw)
                    .ok()
                    .and_then(|s| serde_json::from_str::<WatchFirstReply>(s).ok())
                    .map(|v| (v.ok, v.error.map(Cow::into_owned)));
                raw.clear();
                match parsed {
                    Some((true, _)) => emit_status(true, None),
                    Some((false, err)) => {
                        emit_status(
                            false,
                            Some(err.unwrap_or_else(|| "peer watch refused".into())),
                        );
                        return;
                    }
                    None => {
                        emit_status(false, Some("bad reply from Switchyard".into()));
                        return;
                    }
                }
            }
            _ => {
                emit_status(false, Some("Switchyard closed the watch stream".into()));
                return;
            }
        }
        // Fetch an immediate full snapshot so the drawer populates without
        // waiting for the next 1 s tick.
        if !handle.is_cancelled() {
            if let Ok(r) = call_peer(
                &sock,
                &peer,
                &Request::Snapshot {
                    full: true,
                    host: None,
                },
                Duration::from_secs(5),
            ) {
                if let Some(snap) = r.snapshot {
                    let frame = event_frame(&Event::RemoteSnapshot {
                        host: peer.clone(),
                        snapshot: snap,
                    });
                    let mut st = shared.state.lock().unwrap();
                    if !handle.is_cancelled() && st.focus.as_deref() == Some(peer.as_str()) {
                        broadcast(&mut st.boards, &frame);
                    }
                }
            }
        }
        loop {
            if handle.is_cancelled() {
                break;
            }
            match read_line_capped_bytes(&mut reader, &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let frame_opt = std::str::from_utf8(&raw).ok().and_then(|line| {
                let v = serde_json::from_str::<WatchEventRaw>(line).ok()?;
                if v.event.as_deref() != Some("rh_snapshot") {
                    return None;
                }
                let snap_raw = v.snap.filter(|r| r.get().starts_with('{'))?;
                let mut frame = serde_json::to_vec(&RemoteSnapshotRaw {
                    event: "remote_snapshot",
                    host: &peer,
                    snapshot: snap_raw,
                })
                .unwrap_or_default();
                if frame.is_empty() {
                    return None;
                }
                frame.push(b'\n');
                Some(Arc::<[u8]>::from(frame))
            });
            raw.clear();
            if raw.capacity() > SHRINK_AT {
                raw.shrink_to(KEEP_CAP);
            }
            if let Some(frame) = frame_opt {
                let mut st = shared.state.lock().unwrap();
                if !handle.is_cancelled() && st.focus.as_deref() == Some(peer.as_str()) {
                    broadcast(&mut st.boards, &frame);
                }
            }
        }
        if !handle.is_cancelled() {
            emit_status(false, Some("live stream disconnected".into()));
        }
        if let Ok(mut slot) = handle.stream.lock() {
            *slot = None;
        }
    }
}

#[cfg(unix)]
pub use imp::*;

#[cfg(not(unix))]
#[allow(dead_code)]
pub fn call_peer(
    _sock: &std::path::Path,
    _peer: &str,
    _req: &Request,
    _timeout: Duration,
) -> Result<Reply> {
    Err(anyhow!(
        "Switchyard fleet is not supported on this platform"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rh_core::model::Level;
    use serde_json::json;

    #[test]
    fn merge_prefers_manual_tcp_on_collision() {
        let tcp = vec![RemoteHost {
            name: "rime".into(),
            source: "tcp".into(),
            addr: "10.0.0.1".into(),
            ..Default::default()
        }];
        let yard = vec![
            RemoteHost {
                name: "rime".into(),
                source: "switchyard".into(),
                addr: "yard@rime".into(),
                ..Default::default()
            },
            RemoteHost {
                name: "hoarfrost".into(),
                source: "switchyard".into(),
                addr: "yard@hoarfrost".into(),
                ..Default::default()
            },
        ];
        let merged = merge_remotes(&tcp, &yard);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].source, "tcp");
        assert_eq!(merged[1].name, "hoarfrost");
        assert_eq!(merged[1].source, "switchyard");
    }

    #[test]
    fn parse_peers_handles_health_missing_health_and_down() {
        let snap = json!({
            "event": "snapshot",
            "tasks": [{"id": "big", "log": "ignored payload"}],
            "peers": [
                {
                    "name": "rime",
                    "host": "yard@192.168.1.51",
                    "state": "up",
                    "health": {
                        "proto": 1,
                        "host": {"name": "rime", "os": "Linux", "kernel": "6.12", "uptime": 100.0},
                        "lamp": {
                            "level": "act",
                            "reasons": [
                                {"level": "act", "rank": 1, "text": "Iceberg degraded", "tab": "storage", "key": "array:Iceberg"},
                                {"level": "act", "rank": 2, "text": "loop", "tab": "network", "key": "remote:frostyarch"}
                            ],
                            "acked": [], "unwatched": [], "blind": false
                        },
                        "session": null,
                        "now": 10.0
                    }
                },
                {
                    "name": "hoarfrost",
                    "host": "yard@192.168.1.14",
                    "state": "up"
                }
            ]
        });
        let first = parse_fleet_line(&snap.to_string(), &[]).unwrap();
        assert_eq!(first.len(), 2);
        let rime = &first[0];
        assert!(rime.online && rime.ever && rime.inspectable && !rime.stale);
        assert_eq!(rime.level, Level::Act);
        assert_eq!(rime.reasons.len(), 1);
        assert_eq!(rime.reasons[0].key, "array:Iceberg");
        let hoar = &first[1];
        assert!(!hoar.online && !hoar.ever && !hoar.inspectable);

        let down_snap = json!({
            "event": "snapshot",
            "peers": [{"name": "rime", "host": "yard@192.168.1.51", "state": "down", "reason": "ssh timeout"}]
        });
        let down = parse_fleet_line(&down_snap.to_string(), &first).unwrap();
        assert!(!down[0].online && down[0].ever && !down[0].inspectable);
        assert_eq!(down[0].detail, "ssh timeout");

        // Non-snapshot events are ignored cleanly.
        assert!(parse_fleet_line(r#"{"event":"log","line":"hi"}"#, &[]).is_none());
    }

    #[test]
    fn fleet_event_skips_unknown_fields_and_invalid_peer_health() {
        let line = json!({
            "event": "snapshot",
            "history": [{"a": 1, "b": [1, 2, 3]}],
            "extra_nested": {"huge": {"nested": "ignored"}},
            "peers": [
                {"name": "", "host": "x", "state": "up"},
                {"host": "missing-name", "state": "up"},
                {
                    "name": "bad",
                    "host": "yard@bad",
                    "state": "up",
                    "health": "not-an-object"
                },
                {
                    "name": "good",
                    "host": "yard@good",
                    "state": "up",
                    "reason": "ok",
                    "health": {
                        "proto": 1,
                        "host": {"name": "good", "os": "Linux", "kernel": "6.12", "uptime": 5.0},
                        "lamp": {"level": "calm", "reasons": [], "acked": [], "unwatched": [], "blind": false},
                        "now": 1.0
                    }
                }
            ]
        })
        .to_string();
        let peers = parse_fleet_line(&line, &[]).unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].name, "bad");
        assert!(!peers[0].online && !peers[0].inspectable);
        assert_eq!(peers[1].name, "good");
        assert!(peers[1].online && peers[1].inspectable);
    }

    #[test]
    fn a_peer_that_never_answers_is_overdue_unless_it_sleeps() {
        let peer = |name: &str, state: &str| FleetPeer {
            name: Some(name.into()),
            state: state.into(),
            ..Default::default()
        };
        let mut seen = FirstSeen::default();
        let mut at = |mono: f64| {
            merge_decoded_peers(
                decode_peers(vec![
                    peer("rime", "down"),
                    peer("deck", "down"),
                    peer("bare", "up"),
                ]),
                &[],
                &["deck".into()],
                &mut seen,
                mono,
            )
            .iter()
            .map(|h| h.overdue)
            .collect::<Vec<_>>()
        };
        assert_eq!(at(10.0), [false, false, false]);
        assert_eq!(at(131.0), [true, false, false]);
    }
}
