//! The daemon socket: newline-delimited JSON, one request per line
//! (`{"cmd":"toggle","anchor":{...}}`), and events to subscribers
//! (`{"event":"show",...}`).

use crate::model::Snapshot;
use crate::Anchor;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

/// The wire format's number: in a `ping` reply, every snapshot event and the
/// view other machines read. It goes up when a reader of the old format would
/// misread the new one; a new field or a new word in an enum does not need
/// it, because readers ignore the one and have a fallback for the other.
pub const PROTO: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubKind {
    /// Snapshots and show/hide events, for the drawer.
    Board,
    /// Waybar JSON lines, already formatted.
    Bar,
    /// Compact lamp views emitted on connect and whenever the lamp changes.
    Lamp,
    /// Live snapshots for a remote viewer without desktop show/hide events.
    RemoteBoard,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    /// The latest snapshot. With `full`, a fresh one that also has what the
    /// daemon otherwise collects only for an open drawer (apps, ports,
    /// network by app).
    Snapshot {
        #[serde(default)]
        full: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    Subscribe {
        kind: SubKind,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default)]
        tab: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default)]
        tab: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    Hide,
    /// Focuses the drawer on a remote Switchyard peer (`Some`) or back on this
    /// machine (`None`), starting or stopping the on-demand 1 s watch stream.
    Focus {
        #[serde(default)]
        host: Option<String>,
    },
    /// The drawer reports whether it is on screen, which sets how often the
    /// daemon samples.
    BoardVisible {
        visible: bool,
        /// The tab on show, so what only other tabs show is collected less
        /// often. Without one, everything is collected every time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
    },
    /// Starts (`true`) or ends (`false`) a recording session; without `on`
    /// it toggles. The reply carries the snapshot taken after the change.
    Session {
        #[serde(default)]
        on: Option<bool>,
    },
    /// Acknowledges a lit reason by its key, for `secs` or until it clears.
    /// The reply carries the snapshot after.
    Ack {
        key: String,
        #[serde(default)]
        secs: Option<f64>,
    },
    /// Takes an acknowledgement back.
    Unack {
        key: String,
    },
    /// Stops the daemon and the drawer, for `rh restart` and for replacing a
    /// daemon whose binary was upgraded.
    Quit,
    /// The last `span` seconds of the vital signs (at most a day), a point
    /// every `step` seconds (at least a minute). The reply carries `trend`.
    Trend {
        span: f64,
        #[serde(default)]
        step: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    /// Daily SMART write/wear/temp history (`smart-history.json`).
    SmartHistory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Box<Snapshot>>,
    /// In a `trend` reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trend: Option<crate::model::Trend>,
    /// In a `smart_history` reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_history: Option<crate::smart::SmartHistory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// In a `ping` reply: the wire format ([`PROTO`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proto: Option<u32>,
    /// In a `ping` reply: the daemon's process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// In a `ping` reply: when the daemon started (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<f64>,
    /// In a `ping` reply: the daemon's binary was replaced by an upgrade, so
    /// it is running old code and should be restarted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// In a `ping` reply: seconds since the daemon finished its last sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_age: Option<f64>,
}

impl Reply {
    pub fn ok() -> Reply {
        Reply {
            ok: true,
            ..Default::default()
        }
    }

    pub fn err(e: impl ToString) -> Reply {
        Reply {
            ok: false,
            error: Some(e.to_string()),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Snapshot {
        /// The daemon's wire format; 0 from a daemon before 0.5.
        #[serde(default)]
        proto: u32,
        snapshot: Box<Snapshot>,
    },
    /// Compact lamp view for bridges such as Switchyard (`SubKind::Lamp`).
    Lamp {
        #[serde(default)]
        proto: u32,
        view: Box<crate::remote::View>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default)]
        tab: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default)]
        tab: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    /// Live snapshot for the currently focused remote host.
    RemoteSnapshot {
        host: String,
        snapshot: Box<Snapshot>,
    },
    /// Status or error for the currently focused remote host stream.
    RemoteStatus {
        host: String,
        online: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Hide,
    /// The daemon is going away for good (a restart or an upgrade): the
    /// drawer exits, and the daemon starts the new one when it is needed.
    Quit,
    /// An event this build does not know, from a newer daemon.
    #[serde(other)]
    Unknown,
}

/// Borrowed snapshot event serializer to avoid cloning `Snapshot` on broadcast.
#[derive(Serialize)]
pub struct SnapshotEventRef<'a> {
    pub event: &'static str,
    pub proto: u32,
    pub snapshot: &'a Snapshot,
}

/// Borrowed lamp event serializer.
#[derive(Serialize)]
pub struct LampEventRef<'a> {
    pub event: &'static str,
    pub proto: u32,
    pub view: &'a crate::remote::View,
}

/// Borrowed snapshot reply serializer.
#[derive(Serialize)]
pub struct SnapshotReplyRef<'a> {
    pub ok: bool,
    pub snapshot: &'a Snapshot,
}

/// The line a waybar `custom` module with `"return-type": "json"` reads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BarLine {
    pub text: String,
    pub class: String,
    pub alt: String,
    pub tooltip: String,
    /// CPU use, memory use and the first GPU's use, each 0 to 1, for a bar
    /// that draws them (Gantry). A negative one has no reading. Empty while
    /// the lamp is offline.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rings: Vec<f64>,
}

#[cfg(unix)]
mod client {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    /// Reusable client connection for issuing multiple requests over one socket.
    pub struct Client {
        reader: BufReader<std::os::unix::net::UnixStream>,
        buf: String,
        last_timeout: Option<std::time::Duration>,
    }

    impl Client {
        pub fn connect() -> Result<Self> {
            let s = crate::transport::connect()?;
            Ok(Self {
                reader: BufReader::new(s),
                buf: String::with_capacity(256),
                last_timeout: None,
            })
        }

        pub fn request_within(
            &mut self,
            req: &Request,
            timeout: std::time::Duration,
        ) -> Result<Reply> {
            let s = self.reader.get_mut();
            if self.last_timeout != Some(timeout) {
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))?;
                self.last_timeout = Some(timeout);
            }
            let mut line = serde_json::to_vec(req)?;
            line.push(b'\n');
            s.write_all(&line)?;
            self.buf.clear();
            let n = self.reader.read_line(&mut self.buf)?;
            if n == 0 {
                return Err(anyhow!("bad reply from daemon: connection closed"));
            }
            serde_json::from_str(&self.buf).map_err(|e| anyhow!("bad reply from daemon: {e}"))
        }

        pub fn request(&mut self, req: &Request) -> Result<Reply> {
            self.request_within(req, std::time::Duration::from_secs(5))
        }

        /// Waits for the daemon to close its end of the socket (used after `Quit`).
        pub fn wait_closed(&mut self, timeout: std::time::Duration) {
            self.last_timeout = None;
            let s = self.reader.get_mut();
            let _ = s.set_read_timeout(Some(timeout));
            let mut sink = [0u8; 64];
            loop {
                match std::io::Read::read(s, &mut sink) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    }

    /// Sends one request and reads one reply.
    pub fn request(req: &Request) -> Result<Reply> {
        request_within(req, std::time::Duration::from_secs(5))
    }

    /// Like [`request`], giving up after `timeout` instead of five seconds.
    pub fn request_within(req: &Request, timeout: std::time::Duration) -> Result<Reply> {
        let mut c = Client::connect()?;
        c.request_within(req, timeout)
    }

    /// Subscribes and returns the raw Unix stream so callers can set read timeouts.
    pub fn subscribe_raw_stream(kind: SubKind) -> Result<std::os::unix::net::UnixStream> {
        let mut s = crate::transport::connect()?;
        let mut line = serde_json::to_string(&Request::Subscribe { kind })?;
        line.push('\n');
        s.write_all(line.as_bytes())?;
        Ok(s)
    }

    /// Subscribes and yields raw lines until the daemon goes away.
    pub fn subscribe_raw(kind: SubKind) -> Result<impl Iterator<Item = std::io::Result<String>>> {
        Ok(BufReader::new(subscribe_raw_stream(kind)?).lines())
    }

    /// Subscribes and yields parsed events until the daemon goes away. A line
    /// that does not parse is an `Err` and the stream goes on.
    pub fn subscribe(
        kind: SubKind,
    ) -> Result<impl Iterator<Item = std::result::Result<Event, serde_json::Error>>> {
        Ok(subscribe_raw(kind)?
            .map_while(std::io::Result::ok)
            .map(|l| serde_json::from_str::<Event>(&l)))
    }
}

#[cfg(unix)]
pub use client::*;

#[cfg(not(unix))]
pub fn request(_req: &Request) -> Result<Reply> {
    Err(anyhow!(
        "the Roundhouse daemon does not run on this platform yet"
    ))
}

#[cfg(not(unix))]
pub fn request_within(req: &Request, _timeout: std::time::Duration) -> Result<Reply> {
    request(req)
}

#[cfg(not(unix))]
pub fn subscribe_raw(_kind: SubKind) -> Result<std::iter::Empty<std::io::Result<String>>> {
    Err(anyhow!(
        "the Roundhouse daemon does not run on this platform yet"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_shapes() {
        let r: Request = serde_json::from_str(r#"{"cmd":"toggle","tab":"storage"}"#).unwrap();
        assert_eq!(
            r,
            Request::Toggle {
                anchor: None,
                tab: Some("storage".into()),
                host: None,
            }
        );
        let s = serde_json::to_string(&Request::Subscribe { kind: SubKind::Bar }).unwrap();
        assert_eq!(s, r#"{"cmd":"subscribe","kind":"bar"}"#);
        let s = serde_json::to_string(&Request::Subscribe {
            kind: SubKind::Lamp,
        })
        .unwrap();
        assert_eq!(s, r#"{"cmd":"subscribe","kind":"lamp"}"#);
        let s = serde_json::to_string(&Request::Subscribe {
            kind: SubKind::RemoteBoard,
        })
        .unwrap();
        assert_eq!(s, r#"{"cmd":"subscribe","kind":"remote_board"}"#);
        let s = serde_json::to_string(&Request::BoardVisible {
            visible: true,
            tab: None,
        })
        .unwrap();
        assert_eq!(s, r#"{"cmd":"board_visible","visible":true}"#);
        let r: Request = serde_json::from_str(r#"{"cmd":"snapshot"}"#).unwrap();
        assert_eq!(
            r,
            Request::Snapshot {
                full: false,
                host: None,
            }
        );
        let r: Request = serde_json::from_str(r#"{"cmd":"focus","host":"rime"}"#).unwrap();
        assert_eq!(
            r,
            Request::Focus {
                host: Some("rime".into()),
            }
        );
        let s = serde_json::to_string(&Request::Quit).unwrap();
        assert_eq!(s, r#"{"cmd":"quit"}"#);
        let r: Request = serde_json::from_str(r#"{"cmd":"smart_history","host":"rime"}"#).unwrap();
        assert_eq!(
            r,
            Request::SmartHistory {
                host: Some("rime".into()),
            }
        );
    }

    #[test]
    fn event_shapes() {
        let e = serde_json::to_string(&Event::Hide).unwrap();
        assert_eq!(e, r#"{"event":"hide"}"#);
        let e = serde_json::to_string(&Event::Quit).unwrap();
        assert_eq!(e, r#"{"event":"quit"}"#);
        // A newer daemon's event is not a broken stream.
        let e: Event = serde_json::from_str(r#"{"event":"dance","to":"waltz"}"#).unwrap();
        assert_eq!(e, Event::Unknown);
    }

    #[test]
    fn stale_shows_only_when_set() {
        let r = serde_json::to_string(&Reply::ok()).unwrap();
        assert_eq!(r, r#"{"ok":true}"#);
        let stale = Reply {
            stale: true,
            ..Reply::ok()
        };
        let r = serde_json::to_string(&stale).unwrap();
        assert_eq!(r, r#"{"ok":true,"stale":true}"#);
        // A reply from an older daemon has no `stale` or `sample_age`.
        let r: Reply = serde_json::from_str(r#"{"ok":true,"version":"0.3.0"}"#).unwrap();
        assert!(!r.stale);
        assert_eq!(r.sample_age, None);
        let aged = Reply {
            sample_age: Some(2.5),
            ..Reply::ok()
        };
        assert_eq!(
            serde_json::to_string(&aged).unwrap(),
            r#"{"ok":true,"sample_age":2.5}"#
        );
    }
}
