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
#[cfg_attr(not(unix), allow(dead_code))]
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

/// Folds already-decoded Switchyard peers with `prev` (preserving cached view
/// metadata when a peer temporarily omits `health`).
#[cfg_attr(not(unix), allow(dead_code))]
pub fn merge_decoded_peers(peers: Vec<DecodedPeer>, prev: &[RemoteHost]) -> Vec<RemoteHost> {
    peers
        .into_iter()
        .map(|p| {
            let before = prev.iter().find(|h| h.name == p.name);
            let has_health = p.view.is_some();
            let up = p.state == "up";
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
                sleeps: false,
                ever: has_health || before.is_some_and(|b| b.ever),
                auth_failed: false,
                overdue: false,
                blind,
                // Push-driven Switchyard peers do not use 30 s HTTP polling staleness.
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

/// Decodes one line from `yard.sock` and returns the parsed peers only when
/// `event == "snapshot"`.
#[cfg(test)]
pub fn parse_fleet_line(line: &str, prev: &[RemoteHost]) -> Option<Vec<RemoteHost>> {
    let ev: FleetEvent = serde_json::from_str(line).ok()?;
    if ev.event.as_deref() != Some("snapshot") {
        return None;
    }
    Some(merge_decoded_peers(decode_peers(ev.peers), prev))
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
    use crate::daemon::{broadcast, broadcast_event, event_line, Shared};
    use rh_core::model::Snapshot;
    use rh_core::protocol::Event;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    /// Watches `yard.sock` (`kind: "snapshot"`) quietly and folds peers into
    /// `st.yard_remotes` / `st.remotes`.
    pub fn watch_fleet(shared: Shared) {
        let (lock, cv) = &*shared;
        loop {
            let (enabled, sock) = {
                let st = lock.lock().unwrap();
                (st.cfg.remote.switchyard, socket_path(&st.cfg))
            };
            let Some(path) = sock.filter(|_| enabled) else {
                clear_yard(&shared);
                std::thread::sleep(Duration::from_secs(5));
                continue;
            };
            let stream = UnixStream::connect(&path).and_then(|mut s| {
                s.set_write_timeout(Some(Duration::from_secs(5)))?;
                s.set_read_timeout(Some(Duration::from_secs(5)))?;
                s.write_all(br#"{"cmd":"subscribe","kind":"snapshot"}"#)?;
                s.write_all(b"\n")?;
                s.flush()?;
                Ok(s)
            });
            let stream = match stream {
                Ok(s) => s,
                Err(_) => {
                    clear_yard(&shared);
                    let st = lock.lock().unwrap();
                    let _ = cv.wait_timeout(st, Duration::from_secs(10));
                    continue;
                }
            };
            let mut reader = BufReader::new(stream);
            let mut buf = String::new();
            loop {
                let (still_on, cur_path) = {
                    let st = lock.lock().unwrap();
                    (st.cfg.remote.switchyard, socket_path(&st.cfg))
                };
                if !still_on || cur_path.as_ref() != Some(&path) {
                    break;
                }
                buf.clear();
                match reader.read_line(&mut buf) {
                    Ok(0) => {
                        clear_yard(&shared);
                        std::thread::sleep(Duration::from_secs(5));
                        break;
                    }
                    Ok(_) => {
                        let Ok(ev) = serde_json::from_str::<FleetEvent>(&buf) else {
                            continue;
                        };
                        if ev.event.as_deref() != Some("snapshot") {
                            continue;
                        }
                        let decoded = decode_peers(ev.peers);
                        let mut st = lock.lock().unwrap();
                        let open = st.active();
                        let next = merge_decoded_peers(decoded, &st.yard_remotes);
                        let changed = crate::daemon::remotes_changed(&st.yard_remotes, &next, open);
                        st.yard_remotes = next;
                        let merged = merge_remotes(&st.tcp_remotes, &st.yard_remotes);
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
                        continue;
                    }
                    Err(_) => {
                        clear_yard(&shared);
                        std::thread::sleep(Duration::from_secs(5));
                        break;
                    }
                }
            }
        }
    }

    fn clear_yard(shared: &Shared) {
        let (lock, cv) = &**shared;
        let mut st = lock.lock().unwrap();
        if !st.yard_remotes.is_empty() {
            st.yard_remotes.clear();
            st.remotes = merge_remotes(&st.tcp_remotes, &st.yard_remotes);
            st.wake = true;
            cv.notify_all();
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
        let line = serde_json::json!({
            "cmd": "peer_rh_call",
            "peer": peer,
            "req": req,
        });
        writeln!(s, "{line}")?;
        s.flush()?;
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out)?;
        if out.trim().is_empty() {
            return Err(anyhow!("Switchyard closed the connection without replying"));
        }
        let outer: serde_json::Value =
            serde_json::from_str(&out).map_err(|e| anyhow!("bad reply from Switchyard: {e}"))?;
        if outer.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let msg = outer
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("remote request failed");
            return Err(anyhow!("{msg}"));
        }
        let rh_val = outer
            .get("rh")
            .ok_or_else(|| anyhow!("Switchyard returned no Roundhouse payload"))?;
        serde_json::from_value::<Reply>(rh_val.clone())
            .map_err(|e| anyhow!("bad Roundhouse reply from {peer}: {e}"))
    }

    /// Streams live snapshots from `peer` via `peer_rh_watch` until cancelled
    /// or the link drops.
    pub fn watch_peer(sock: PathBuf, peer: String, handle: FocusHandle, shared: Shared) {
        let emit_status = |online: bool, error: Option<String>| {
            if handle.is_cancelled() {
                return;
            }
            let mut st = shared.0.lock().unwrap();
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
        let req = serde_json::json!({"cmd": "peer_rh_watch", "peer": peer});
        if writeln!(s, "{req}").and_then(|()| s.flush()).is_err() {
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
        let mut lines = BufReader::new(read_half).lines();
        // First line is Reply::ok() or Reply::err().
        match lines.next() {
            Some(Ok(first)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&first) {
                    if v.get("ok").and_then(|o| o.as_bool()) != Some(true) {
                        let msg = v
                            .get("error")
                            .and_then(|e| e.as_str())
                            .unwrap_or("peer watch refused")
                            .to_string();
                        emit_status(false, Some(msg));
                        return;
                    }
                }
                emit_status(true, None);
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
                    let line = event_line(&Event::RemoteSnapshot {
                        host: peer.clone(),
                        snapshot: snap,
                    });
                    let mut st = shared.0.lock().unwrap();
                    if !handle.is_cancelled() && st.focus.as_deref() == Some(peer.as_str()) {
                        broadcast(&mut st.boards, &line);
                    }
                }
            }
        }
        for line in lines {
            if handle.is_cancelled() {
                break;
            }
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if v.get("event").and_then(|e| e.as_str()) == Some("rh_snapshot") {
                if let Some(snap_val) = v.get("snap") {
                    if let Ok(snap) = serde_json::from_value::<Snapshot>(snap_val.clone()) {
                        let line = event_line(&Event::RemoteSnapshot {
                            host: peer.clone(),
                            snapshot: Box::new(snap),
                        });
                        let mut st = shared.0.lock().unwrap();
                        if !handle.is_cancelled() && st.focus.as_deref() == Some(peer.as_str()) {
                            broadcast(&mut st.boards, &line);
                        }
                    }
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
}
