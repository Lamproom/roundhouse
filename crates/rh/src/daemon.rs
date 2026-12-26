//! The daemon: samples the machine, keeps the latest snapshot, serves the
//! socket, feeds the bar module, and starts the drawer the first time it is
//! asked for.
//!
//! It samples every second while the drawer is open and every five seconds
//! while it is closed, when only the lamp and the pinned number need data.
//!
//! Nothing writes to a socket while holding the state lock: each subscriber
//! has its own writer thread fed by a small queue, so a frozen drawer can
//! never stall a snapshot reply. Other machines are asked on their own thread
//! for the same reason.

use rh_core::collect::Collector;
use rh_core::config::Config;
use rh_core::model::Snapshot;
use rh_core::protocol::{Event, Reply, Request, SubKind};
use rh_core::transport::{Listener, Stream};
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

const OPEN_EVERY: Duration = Duration::from_secs(1);
const CLOSED_EVERY: Duration = Duration::from_secs(5);
const SAMPLE_STALE: Duration = Duration::from_secs(30);
const BAR_KEEPALIVE: Duration = Duration::from_secs(10);

type LampSig = (
    String,
    rh_core::model::Lamp,
    Option<rh_core::model::Session>,
);

pub(crate) struct State {
    pub(crate) cfg: Config,
    cfg_error: Option<String>,
    snap: Snapshot,
    /// Monotonic counter bumped whenever `snap` is replaced or mutated.
    snap_gen: u64,
    visible: bool,
    pub(crate) boards: Vec<Sub>,
    remote_boards: Vec<Sub>,
    bars: Vec<Sub>,
    lamps: Vec<Sub>,
    /// Last lamp signature emitted (host name, lamp, session) so `SubKind::Lamp`
    /// sends only on semantic changes rather than every clock tick.
    last_lamp_sig: Option<LampSig>,
    /// Monotonic clock origin for durations that must ignore wall-clock steps.
    started_mono: Instant,
    /// When the sampler last finished a sample.
    last_sample: Option<Instant>,
    /// When a line was last broadcast to subscribed bars.
    bar_sent: Instant,
    /// `(dev, ino)` of this daemon's bound Unix socket.
    socket_id: (u64, u64),
    /// The recording session started with `rh session on`, while one is on.
    session: Option<rh_core::model::Session>,
    /// The session `session.auto` started because an app is recording.
    auto: AutoSession,
    /// Reasons acknowledged with `rh ack`.
    acks: rh_core::ack::Acks,
    /// Take a sample now rather than at the next tick.
    pub(crate) wake: bool,
    /// Deep samples still owed to `rh status` with the drawer closed.
    deep: u32,
    /// Deep samples taken so far.
    deep_done: u64,
    /// Manual TCP peers (`remote.hosts`).
    pub(crate) tcp_remotes: Vec<rh_core::model::RemoteHost>,
    /// Switchyard-discovered peers (`yard.sock`).
    pub(crate) yard_remotes: Vec<rh_core::model::RemoteHost>,
    /// Merged view of `tcp_remotes` and `yard_remotes` (manual TCP wins).
    pub(crate) remotes: Vec<rh_core::model::RemoteHost>,
    /// Currently focused remote host in the drawer, and its watch cancel handle.
    pub(crate) focus: Option<String>,
    focus_cancel: Option<crate::switchyard::FocusHandle>,
    bar_line: String,
    /// A show the drawer has not received yet because it is still starting.
    pending: Option<Event>,
    board_started: Option<Instant>,
    /// A day of the vital signs, a point a minute, for the drawer's chart.
    trends: rh_core::trend::Trends,
}

/// When this daemon started, for `ping`.
static STARTED: std::sync::OnceLock<f64> = std::sync::OnceLock::new();

pub(crate) type Shared = Arc<(Mutex<State>, Condvar)>;

/// How long a recording must stay stopped before an automatic session ends.
const AUTO_RELEASE: f64 = 30.0;

/// A session started by a recording app (`session.auto`).
#[derive(Default)]
struct AutoSession {
    on: Option<rh_core::model::Session>,
    /// When the recording stopped, while it has.
    quiet_since: Option<f64>,
    /// `rh session off` ended it; stay off until the recording stops.
    dismissed: bool,
}

impl AutoSession {
    /// Follows whether a matching app is recording, at `(wall, mono)`.
    fn update(&mut self, recording: bool, wall: f64, mono: f64) {
        if recording {
            self.quiet_since = None;
            if !self.dismissed {
                self.on.get_or_insert(rh_core::model::Session {
                    since: wall,
                    auto: true,
                });
            }
            return;
        }
        self.dismissed = false;
        let quiet = *self.quiet_since.get_or_insert(mono);
        if mono - quiet >= AUTO_RELEASE {
            self.on = None;
        }
    }
}

impl State {
    fn mono(&self) -> f64 {
        self.started_mono.elapsed().as_secs_f64()
    }

    /// The session in effect: one started by hand wins.
    fn session(&self) -> Option<rh_core::model::Session> {
        self.session.clone().or_else(|| self.auto.on.clone())
    }

    /// True while a local drawer or any remote viewer is watching live stats.
    pub(crate) fn active(&self) -> bool {
        self.visible || !self.remote_boards.is_empty()
    }
}

/// Whether an app is recording from a card that may start a session.
fn recording(audio: &rh_core::model::Audio, cards: &[String]) -> bool {
    audio
        .streams
        .iter()
        .any(|s| s.capture && (cards.is_empty() || cards.iter().any(|c| c == &s.card)))
}

/// Lines a subscriber may fall behind before it misses some.
const QUEUE: usize = 8;

fn send_line(s: &mut Stream, line: &str) -> bool {
    s.write_all(line.as_bytes())
        .and_then(|_| s.write_all(b"\n"))
        .and_then(|_| s.flush())
        .is_ok()
}

/// A subscriber: the queue its writer thread drains.
pub(crate) struct Sub {
    id: u64,
    tx: SyncSender<Arc<str>>,
    writer: std::thread::JoinHandle<()>,
}

impl Sub {
    /// Waits until everything queued is written, or the socket gave up.
    fn finish(self) {
        let Sub { tx, writer, .. } = self;
        drop(tx);
        let _ = writer.join();
    }
}

/// Gives a subscribed stream its own writer thread. The thread ends, and the
/// queue disconnects, when a write fails or times out.
fn subscriber(mut stream: Stream, first: &[String]) -> Option<Sub> {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let (tx, rx) = sync_channel::<Arc<str>>(QUEUE);
    for line in first {
        tx.try_send(line.as_str().into()).ok()?;
    }
    let writer = std::thread::spawn(move || {
        for line in rx {
            if !send_line(&mut stream, &line) {
                break;
            }
        }
        // Closed for both directions, so a drawer that was frozen finds out
        // and subscribes again.
        let _ = stream.shutdown(std::net::Shutdown::Both);
    });
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    Some(Sub {
        id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        tx,
        writer,
    })
}

/// Drops a drawer that went away. With none left nothing is visible: a drawer
/// that crashed while open must not keep the daemon sampling for it.
fn drop_board(st: &mut State, cv: &Condvar, id: u64) {
    st.boards.retain(|s| s.id != id);
    if st.boards.is_empty() {
        clear_focus(st);
        if st.visible {
            st.visible = false;
            cv.notify_all();
        }
    }
}

pub(crate) fn broadcast_event(subs: &mut Vec<Sub>, ev: &Event) {
    if !subs.is_empty() {
        broadcast(subs, &event_line(ev));
    }
}

fn reasons_changed(
    prev: &[rh_core::model::Reason],
    next: &[rh_core::model::Reason],
    include_text: bool,
) -> bool {
    if prev.len() != next.len() {
        return true;
    }
    prev.iter().zip(next).any(|(a, b)| {
        a.key != b.key
            || a.level != b.level
            || a.rank != b.rank
            || a.tab != b.tab
            || ((include_text || a.key.is_empty() || b.key.is_empty()) && a.text != b.text)
    })
}

/// Returns whether remote hosts changed enough to wake the sampler early.
/// When `include_text` is false (drawer closed), text-only reason/detail
/// deltas ride the next 5 s tick.
pub(crate) fn remotes_changed(
    prev: &[rh_core::model::RemoteHost],
    next: &[rh_core::model::RemoteHost],
    include_text: bool,
) -> bool {
    if prev.len() != next.len() {
        return true;
    }
    prev.iter().zip(next).any(|(a, b)| {
        a.name != b.name
            || a.online != b.online
            || a.level != b.level
            || a.auth_failed != b.auth_failed
            || a.blind != b.blind
            || a.stale != b.stale
            || a.overdue != b.overdue
            || a.inspectable != b.inspectable
            || a.source != b.source
            || a.state != b.state
            || (include_text && a.detail != b.detail)
            || reasons_changed(&a.reasons, &b.reasons, include_text)
    })
}

fn clear_focus(st: &mut State) {
    st.focus = None;
    if let Some(h) = st.focus_cancel.take() {
        h.cancel();
    }
}

fn set_focus(shared: &Shared, host: Option<String>) {
    let spawn = {
        let mut st = shared.0.lock().unwrap();
        clear_focus(&mut st);
        let Some(name) = host.filter(|h| !h.trim().is_empty()) else {
            return;
        };
        st.focus = Some(name.clone());
        let sock = crate::switchyard::socket_path(&st.cfg);
        let peer = st.yard_remotes.iter().find(|h| h.name == name);
        match (sock, peer) {
            (Some(sock), Some(p)) if p.inspectable => {
                let handle = crate::switchyard::FocusHandle::default();
                st.focus_cancel = Some(handle.clone());
                Some((sock, name, handle))
            }
            (None, _) => {
                broadcast_event(
                    &mut st.boards,
                    &Event::RemoteStatus {
                        host: name,
                        online: false,
                        error: Some("Switchyard socket is not configured or reachable".into()),
                    },
                );
                None
            }
            (_, None) => {
                broadcast_event(
                    &mut st.boards,
                    &Event::RemoteStatus {
                        host: name,
                        online: false,
                        error: Some("host is not a Switchyard peer".into()),
                    },
                );
                None
            }
            (_, Some(_)) => {
                broadcast_event(
                    &mut st.boards,
                    &Event::RemoteStatus {
                        host: name,
                        online: false,
                        error: Some("host is unreachable or has no Roundhouse peer".into()),
                    },
                );
                None
            }
        }
    };
    if let Some((sock, name, handle)) = spawn {
        let s = shared.clone();
        std::thread::spawn(move || crate::switchyard::watch_peer(sock, name, handle, s));
    }
}

/// Drops a remote live-stats subscriber and wakes the sampler if nobody is
/// watching anymore so cadence drops back to 5 s immediately.
fn drop_remote_board(st: &mut State, cv: &Condvar, id: u64) {
    let was_active = st.active();
    st.remote_boards.retain(|s| s.id != id);
    if st.active() != was_active {
        cv.notify_all();
    }
}

/// Queues a line for every subscriber without blocking, and drops the ones
/// that went away. A subscriber whose queue is full skips this line. Returns
/// how many are still subscribed.
pub(crate) fn broadcast(subs: &mut Vec<Sub>, line: &str) -> usize {
    let line: Arc<str> = line.into();
    subs.retain(|s| {
        !matches!(
            s.tx.try_send(line.clone()),
            Err(TrySendError::Disconnected(_))
        )
    });
    subs.len()
}

/// Tells the drawer to quit and exits: `rh restart`, or an upgrade replaced
/// this binary. Bars see their stream end; a replaced bar restarts itself,
/// and the new one starts the new daemon. The drawer starts again on the
/// next click.
/// How often the trend is written to disk; it is written on the way out too.
const TREND_SAVE_EVERY: Duration = Duration::from_secs(600);

fn save_trends(t: &rh_core::trend::Trends) {
    if let Err(e) = t.save(&rh_core::trend::file()) {
        eprintln!("rh: cannot save the trend: {e}");
    }
}

fn retire_with(st: &mut State, code: i32) -> ! {
    save_trends(&st.trends);
    let quit: Arc<str> = event_line(&Event::Quit).into();
    for b in std::mem::take(&mut st.boards) {
        // Waits for room rather than skipping: the drawer must hear this.
        // The writer's timeout bounds the wait.
        let _ = b.tx.send(quit.clone());
        b.finish();
    }
    for b in std::mem::take(&mut st.remote_boards) {
        let _ = b.tx.send(quit.clone());
        b.finish();
    }
    // Only remove the socket if its inode still matches the one we bound.
    rh_core::transport::remove_owned_socket();
    eprintln!("rh: exiting");
    std::process::exit(code)
}

fn retire(st: &mut State) -> ! {
    retire_with(st, 0)
}

pub(crate) fn event_line(e: &Event) -> String {
    serde_json::to_string(e).unwrap_or_default()
}

fn load_session() -> Option<rh_core::model::Session> {
    let text = std::fs::read_to_string(rh_core::paths::session_file()).ok()?;
    serde_json::from_str(&text).ok()
}

/// Keeps the session on disk so it survives a daemon restart.
fn save_session(s: Option<&rh_core::model::Session>) {
    let path = rh_core::paths::session_file();
    match s {
        Some(s) => {
            let json = serde_json::to_string(s).unwrap_or_default();
            if let Err(e) = rh_core::paths::write_private(&path, json.as_bytes()) {
                eprintln!("rh: cannot save session: {e}");
            }
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(rh_core::paths::config_file())
        .and_then(|m| m.modified())
        .ok()
}

/// How a drawer that just started ended, once it has.
type Ended = std::sync::mpsc::Receiver<std::process::ExitStatus>;

/// How long a click waits to hear that the drawer it started gave up (a
/// missing library, no display).
const BOARD_GRACE: Duration = Duration::from_millis(400);

/// Starts `rh-board` (see `paths::board`).
fn spawn_board() -> Result<Ended, String> {
    let bin = rh_core::paths::board().ok_or(
        "cannot find rh-board: install it next to rh or on the daemon's PATH, then run `rh doctor`",
    )?;
    let log = rh_core::paths::board_log();
    let out = rh_core::paths::open_private_append(&log);
    let mut cmd = std::process::Command::new(&bin);
    cmd.stdin(std::process::Stdio::null());
    if let Ok(f) = out {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(f).stderr(f2);
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            let _ = tx.send(status);
        }
    });
    Ok(rx)
}

/// Waits a moment to see whether a drawer that just started gave up, and says
/// why a click did nothing if it did.
fn board_verdict(shared: &Shared, started: Result<Option<Ended>, String>) -> Reply {
    let why = match started {
        Ok(None) => return Reply::ok(),
        Ok(Some(ended)) => match ended.recv_timeout(BOARD_GRACE) {
            Ok(status) if !status.success() => {
                let mut why = format!(
                    "the drawer stopped as it started ({status}); see {}",
                    rh_core::paths::board_log().display()
                );
                if std::env::var_os("WAYLAND_DISPLAY").is_none() {
                    why.push_str(
                        ". The daemon has no WAYLAND_DISPLAY: run `systemctl --user import-environment WAYLAND_DISPLAY`, then `rh restart`",
                    );
                }
                why
            }
            // Still running, or a stand-in that ended well.
            _ => return Reply::ok(),
        },
        Err(why) => why,
    };
    eprintln!("rh: {why}");
    // The next click tries again at once.
    let mut st = shared.0.lock().unwrap();
    st.board_started = None;
    st.pending = None;
    Reply::err(why)
}

/// Updates `last_lamp_sig` strictly from what was actually delivered to lamp
/// subscribers, clearing it whenever no lamp subscriber remains.
fn apply_lamp_broadcast(
    last_lamp_sig: &mut Option<LampSig>,
    lamps: &mut Vec<Sub>,
    lamp_ev: Option<(LampSig, String)>,
) {
    match lamp_ev {
        Some((sig, ev)) => {
            if broadcast(lamps, &ev) > 0 {
                *last_lamp_sig = Some(sig);
            } else {
                *last_lamp_sig = None;
            }
        }
        None if lamps.is_empty() => {
            *last_lamp_sig = None;
        }
        None => {}
    }
}

/// Delivers a show or toggle to the drawer, starting it when none is
/// connected. When the drawer is currently hidden, emits one fresh snapshot
/// immediately before `Show`/`Toggle`. JSON encoding happens off `Mutex<State>`,
/// guarded by `snap_gen` so a concurrent sample cannot be overwritten by an
/// older encoded snapshot.
fn to_board(shared: &Shared, ev: Event) -> Result<Option<Ended>, String> {
    let lock = &shared.0;
    let is_show = matches!(ev, Event::Show { .. } | Event::Toggle { .. });
    let initial = {
        let st = lock.lock().unwrap();
        if st.boards.is_empty() {
            None
        } else {
            Some((
                st.snap_gen,
                (!st.visible && st.last_sample.is_some() && is_show).then(|| st.snap.clone()),
            ))
        }
    };
    if let Some((mut gen, mut snap_opt)) = initial {
        let ev_line = event_line(&ev);
        let mut snap_line = snap_opt.take().map(|s| {
            event_line(&Event::Snapshot {
                proto: rh_core::protocol::PROTO,
                snapshot: Box::new(s),
            })
        });
        for attempt in 0..2 {
            let retry = {
                let mut st = lock.lock().unwrap();
                if st.boards.is_empty() {
                    None
                } else if !st.visible && is_show && st.last_sample.is_some() && st.snap_gen != gen {
                    if attempt == 0 {
                        Some((st.snap_gen, st.snap.clone()))
                    } else {
                        // A newer snapshot landed again; skip the stale line.
                        if broadcast(&mut st.boards, &ev_line) > 0 {
                            return Ok(None);
                        }
                        None
                    }
                } else {
                    if !st.visible {
                        if let Some(line) = &snap_line {
                            broadcast(&mut st.boards, line);
                        }
                    }
                    if broadcast(&mut st.boards, &ev_line) > 0 {
                        return Ok(None);
                    }
                    None
                }
            };
            match retry {
                Some((fresh_gen, fresh_snap)) => {
                    gen = fresh_gen;
                    snap_line = Some(event_line(&Event::Snapshot {
                        proto: rh_core::protocol::PROTO,
                        snapshot: Box::new(fresh_snap),
                    }));
                }
                None => break,
            }
        }
    }
    let mut st = lock.lock().unwrap();
    // Nobody to toggle: whatever was asked, the answer is to show.
    let show = match ev {
        Event::Toggle { anchor, tab, host } | Event::Show { anchor, tab, host } => {
            Event::Show { anchor, tab, host }
        }
        other => other,
    };
    if matches!(show, Event::Hide) {
        return Ok(None);
    }
    st.pending = Some(show);
    if st
        .board_started
        .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
    {
        st.board_started = Some(Instant::now());
        return spawn_board().map(Some);
    }
    Ok(None)
}

fn handle(shared: Shared, stream: Stream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut writer = stream;
    let reader = BufReader::new(read_half);
    let mut reader = reader.lines();
    while let Some(line) = reader.next() {
        let Ok(line) = line else { return };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::err(format!("bad request: {e}")))
                        .unwrap_or_default(),
                );
                continue;
            }
        };
        let (lock, cv) = &*shared;
        let reply = match req {
            Request::Ping => {
                let st = lock.lock().unwrap();
                Reply {
                    version: Some(env!("CARGO_PKG_VERSION").into()),
                    pid: Some(std::process::id()),
                    proto: Some(rh_core::protocol::PROTO),
                    started: Some(*STARTED.get_or_init(rh_core::now)),
                    stale: rh_core::paths::exe_replaced(),
                    sample_age: st.last_sample.map(|t| t.elapsed().as_secs_f64()),
                    ..Reply::ok()
                }
            }
            Request::Trend { span, step, host } => {
                if let Some(h) = host {
                    let sock = {
                        let st = lock.lock().unwrap();
                        crate::switchyard::socket_path(&st.cfg)
                    };
                    match sock {
                        Some(sock) => match crate::switchyard::call_peer(
                            &sock,
                            &h,
                            &Request::Trend {
                                span,
                                step,
                                host: None,
                            },
                            Duration::from_secs(10),
                        ) {
                            Ok(r) => r,
                            Err(e) => Reply::err(e),
                        },
                        None => Reply::err("Switchyard socket is not available"),
                    }
                } else {
                    let span = span.clamp(60.0, rh_core::trend::KEEP);
                    let step = step.unwrap_or(span / 60.0);
                    let st = lock.lock().unwrap();
                    Reply {
                        trend: Some(st.trends.view(span, step, rh_core::now())),
                        ..Reply::ok()
                    }
                }
            }
            Request::Quit => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::ok()).unwrap_or_default(),
                );
                retire(&mut lock.lock().unwrap());
            }
            Request::Snapshot { full, host } => {
                if let Some(h) = host {
                    let sock = {
                        let st = lock.lock().unwrap();
                        crate::switchyard::socket_path(&st.cfg)
                    };
                    match sock {
                        Some(sock) => match crate::switchyard::call_peer(
                            &sock,
                            &h,
                            &Request::Snapshot { full, host: None },
                            Duration::from_secs(10),
                        ) {
                            Ok(r) => r,
                            Err(e) => Reply::err(e),
                        },
                        None => Reply::err("Switchyard socket is not available"),
                    }
                } else {
                    let mut st = lock.lock().unwrap();
                    if full && !st.active() {
                        st = full_sample(st, cv);
                    } else if st.last_sample.is_none() {
                        st = cv
                            .wait_timeout_while(st, Duration::from_secs(3), |s| {
                                s.last_sample.is_none()
                            })
                            .unwrap()
                            .0;
                    }
                    if st.last_sample.is_none_or(|t| t.elapsed() > SAMPLE_STALE) {
                        Reply::err("no fresh sample available")
                    } else {
                        Reply {
                            snapshot: Some(Box::new(st.snap.clone())),
                            ..Reply::ok()
                        }
                    }
                }
            }
            Request::Subscribe { kind } => {
                match kind {
                    SubKind::Board => {
                        let snap = lock.lock().unwrap().snap.clone();
                        let snap_line = event_line(&Event::Snapshot {
                            proto: rh_core::protocol::PROTO,
                            snapshot: Box::new(snap),
                        });
                        let mut st = lock.lock().unwrap();
                        let mut first = vec![snap_line];
                        if let Some(p) = st.pending.take() {
                            first.push(event_line(&p));
                        }
                        let Some(sub) = subscriber(writer, &first) else {
                            return;
                        };
                        let id = sub.id;
                        st.boards.push(sub);
                        drop(st);
                        // A drawer sends nothing more here; its end closing
                        // is how it is known to be gone before the next
                        // snapshot fails to reach it.
                        for line in reader {
                            if line.is_err() {
                                break;
                            }
                        }
                        drop_board(&mut lock.lock().unwrap(), cv, id);
                        return;
                    }
                    SubKind::Bar => {
                        let mut st = lock.lock().unwrap();
                        let first: Vec<String> = Some(st.bar_line.clone())
                            .filter(|l| !l.is_empty())
                            .into_iter()
                            .collect();
                        if let Some(sub) = subscriber(writer, &first) {
                            st.bars.push(sub);
                        }
                    }
                    SubKind::Lamp => {
                        let (snap_gen, view) = {
                            let st = lock.lock().unwrap();
                            (
                                st.snap_gen,
                                st.last_sample
                                    .is_some()
                                    .then(|| rh_core::remote::View::of(&st.snap)),
                            )
                        };
                        let first: Vec<String> = view
                            .map(|view| {
                                event_line(&Event::Lamp {
                                    proto: rh_core::protocol::PROTO,
                                    view: Box::new(view),
                                })
                            })
                            .into_iter()
                            .collect();
                        let mut st = lock.lock().unwrap();
                        if let Some(sub) = subscriber(writer, &first) {
                            st.lamps.push(sub);
                            if st.snap_gen != snap_gen {
                                st.last_lamp_sig = None;
                                st.wake = true;
                                cv.notify_all();
                            }
                        }
                    }
                    SubKind::RemoteBoard => {
                        let snap = {
                            let st = lock.lock().unwrap();
                            st.last_sample.is_some().then(|| st.snap.clone())
                        };
                        let first: Vec<String> = snap
                            .map(|snap| {
                                event_line(&Event::Snapshot {
                                    proto: rh_core::protocol::PROTO,
                                    snapshot: Box::new(snap),
                                })
                            })
                            .into_iter()
                            .collect();
                        let Some(sub) = subscriber(writer, &first) else {
                            return;
                        };
                        let id = sub.id;
                        {
                            let mut st = lock.lock().unwrap();
                            let was_active = st.active();
                            st.remote_boards.push(sub);
                            if !was_active {
                                st.wake = true;
                                cv.notify_all();
                            }
                        }
                        for line in reader {
                            if line.is_err() {
                                break;
                            }
                        }
                        drop_remote_board(&mut lock.lock().unwrap(), cv, id);
                        return;
                    }
                }
                // The stream now belongs to its writer thread.
                return;
            }
            Request::Toggle { anchor, tab, host } => {
                let r = to_board(&shared, Event::Toggle { anchor, tab, host });
                board_verdict(&shared, r)
            }
            Request::Show { anchor, tab, host } => {
                let r = to_board(&shared, Event::Show { anchor, tab, host });
                board_verdict(&shared, r)
            }
            Request::Focus { host } => {
                set_focus(&shared, host);
                Reply::ok()
            }
            Request::Hide => {
                let hide = event_line(&Event::Hide);
                let mut st = lock.lock().unwrap();
                st.pending = None;
                broadcast(&mut st.boards, &hide);
                Reply::ok()
            }
            Request::Session { on } => {
                let mut st = lock.lock().unwrap();
                let on = on.unwrap_or(st.session().is_none());
                if on != st.session().is_some() {
                    st.session = on.then(|| rh_core::model::Session {
                        since: rh_core::now(),
                        auto: false,
                    });
                    if !on && st.auto.on.take().is_some() {
                        st.auto.dismissed = true;
                    }
                    save_session(st.session.as_ref());
                    st.wake = true;
                    cv.notify_all();
                }
                let mut snap = st.snap.clone();
                snap.session = st.session();
                Reply {
                    snapshot: Some(Box::new(snap)),
                    ..Reply::ok()
                }
            }
            Request::Ack { key, secs } => {
                let mut st = lock.lock().unwrap();
                let lamp = &st.snap.lamp;
                let mut lit = lamp.reasons.iter().chain(&lamp.acked);
                match lit.find(|r| r.key == key).cloned() {
                    Some(r) => {
                        let prev = st.acks.clone();
                        let wall = rh_core::now();
                        let mono = st.mono();
                        st.acks.add(&r, wall, mono, secs);
                        acks_changed(&mut st, cv, prev, wall, mono)
                    }
                    None => Reply::err(format!("nothing lit has the key `{key}`")),
                }
            }
            Request::Unack { key } => {
                let mut st = lock.lock().unwrap();
                let prev = st.acks.clone();
                if st.acks.remove(&key) {
                    let wall = rh_core::now();
                    let mono = st.mono();
                    acks_changed(&mut st, cv, prev, wall, mono)
                } else {
                    Reply::err(format!("`{key}` is not acknowledged"))
                }
            }
            Request::BoardVisible { visible } => {
                let mut st = lock.lock().unwrap();
                st.visible = visible;
                if !visible {
                    clear_focus(&mut st);
                }
                cv.notify_all();
                Reply::ok()
            }
        };
        if !send_line(
            &mut writer,
            &serde_json::to_string(&reply).unwrap_or_default(),
        ) {
            return;
        }
    }
}

/// Saves the acknowledgements, shows them in the latest snapshot and has the
/// bar and the drawer hear about it now. Reverts on write error so memory and
/// disk never diverge.
fn acks_changed(
    st: &mut State,
    cv: &Condvar,
    prev: rh_core::ack::Acks,
    wall: f64,
    mono: f64,
) -> Reply {
    if let Err(e) = st.acks.save(&rh_core::paths::acks_file()) {
        st.acks = prev;
        return Reply::err(format!("cannot save acknowledgement: {e}"));
    }
    let unreadable = rh_core::ack::unreadable_prefixes(&st.snap);
    let State {
        acks,
        snap,
        snap_gen,
        ..
    } = st;
    acks.apply(&mut snap.lamp, wall, mono, &unreadable);
    *snap_gen = snap_gen.wrapping_add(1);
    let snapshot = Some(Box::new(snap.clone()));
    st.wake = true;
    cv.notify_all();
    Reply {
        snapshot,
        ..Reply::ok()
    }
}

/// Rates are the difference between two samples, so a full snapshot takes
/// two deep ones, this far apart.
const DEEP_GAP: Duration = Duration::from_millis(400);

/// Has the sampler take the two deep samples a full snapshot needs and waits
/// for them, for at most 3 s.
fn full_sample<'a>(
    mut st: std::sync::MutexGuard<'a, State>,
    cv: &Condvar,
) -> std::sync::MutexGuard<'a, State> {
    let want = st.deep_done + 2;
    st.deep = 2;
    st.wake = true;
    cv.notify_all();
    cv.wait_timeout_while(st, Duration::from_secs(3), |s| s.deep_done < want)
        .unwrap()
        .0
}

/// Asks each machine in `remote.hosts` for its lamp, every 5 s while the
/// drawer is open or a host is not answering, and every 15 s otherwise.
fn remote_watcher(shared: Shared) {
    let (lock, cv) = &*shared;
    let mut tracker = rh_core::remote::RemoteTracker::default();
    let started = Instant::now();
    loop {
        let (hosts, visible, prev) = {
            let st = lock.lock().unwrap();
            (
                st.cfg.remote.hosts.clone(),
                st.visible,
                st.tcp_remotes.clone(),
            )
        };
        tracker.prune(&hosts);
        let answers = rh_core::remote::ask_all_status(&hosts);
        let wall = rh_core::now();
        let mono = started.elapsed().as_secs_f64();
        let remotes: Vec<_> = hosts
            .iter()
            .zip(answers)
            .map(|(h, res)| {
                let before = prev.iter().find(|p| p.name == h.name);
                tracker.fold_tracked(before, h, res, wall, mono)
            })
            .collect();
        // A host that is not answering (unless it sleeps), failed auth, or is
        // stale is asked again sooner so recoveries and fixes show up quickly.
        let missing = remotes
            .iter()
            .any(|h| (!h.online && !h.sleeps) || h.auth_failed || h.stale);
        let mut st = lock.lock().unwrap();
        // A host that changed state is news: sample now, not at the next tick.
        st.tcp_remotes = remotes;
        let merged = crate::switchyard::merge_remotes(&st.tcp_remotes, &st.yard_remotes);
        let changed = remotes_changed(&st.remotes, &merged, st.active());
        st.remotes = merged;
        if changed {
            st.wake = true;
            cv.notify_all();
        }
        let every = if visible || missing {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(15)
        };
        let _ = cv
            .wait_timeout_while(st, every, |s| s.visible == visible)
            .unwrap();
    }
}

/// Serves this machine's lamp to other machines on `remote.listen`.
fn remote_server(shared: Shared, addr: std::net::SocketAddr) {
    let mut logged = false;
    let listener = loop {
        match std::net::TcpListener::bind(addr) {
            Ok(l) => break l,
            Err(e) => {
                if !logged {
                    eprintln!("rh: cannot serve the lamp on {addr}: {e} (retrying)");
                    logged = true;
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    };
    eprintln!("rh: serving the lamp on {addr}");
    let serving = Arc::new(rh_core::remote::Serving::default());
    for stream in listener.incoming().flatten() {
        // Anyone past their share waits for the next try.
        let place = match stream.peer_addr() {
            Ok(a) => serving.place(a.ip()),
            Err(_) => None,
        };
        let Some(place) = place else { continue };
        let (view, token) = {
            let st = shared.0.lock().unwrap();
            if st.last_sample.is_some_and(|t| t.elapsed() > SAMPLE_STALE) {
                continue;
            }
            (
                rh_core::remote::View::of(&st.snap),
                st.cfg.remote.token.clone(),
            )
        };
        std::thread::spawn(move || {
            let _place = place;
            rh_core::remote::serve(stream, &token, &view);
        });
    }
}

/// Runs a thread the daemon is no use without. If it panics, the daemon
/// exits instead of staying up with a frozen lamp: systemd or the bar starts
/// a fresh one, and until then the bar says offline.
fn essential(name: &'static str, f: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        // The panic's own message is already on stderr (the daemon log).
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
            eprintln!("rh: the {name} thread failed; exiting");
            std::process::exit(PANICKED);
        }
    });
}

/// The exit status after an essential thread panicked (what Rust uses when
/// the main thread does).
const PANICKED: i32 = 101;

/// Exits if the sampler stalls past `SAMPLE_STALE` so systemd or the bar starts
/// a fresh daemon instead of leaving clients reading a frozen lamp.
fn watchdog(shared: Shared) {
    let (lock, _) = &*shared;
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let mut st = lock.lock().unwrap();
        let stalled = st.last_sample.unwrap_or(st.started_mono).elapsed() > SAMPLE_STALE;
        if stalled {
            eprintln!(
                "rh: sampler has not finished a sample in {}s; exiting",
                SAMPLE_STALE.as_secs()
            );
            retire_with(&mut st, PANICKED);
        }
    }
}

fn sampler(shared: Shared) {
    let mut collector = Collector::new();
    let mut mtime = config_mtime();
    let mut lamp = rh_core::lamp::LampState::new();
    let mut history = rh_core::history::Recorder::new();
    let mut trend_saved = Instant::now();
    let (lock, cv) = &*shared;
    // Ticks keep a fixed rate: the next one is due an interval after the
    // last was due, not an interval after the work finished.
    let mut due = Instant::now();
    let mut was_active = false;
    loop {
        // Tests make the sampler panic, to see that the daemon goes with it.
        if cfg!(debug_assertions) && std::env::var_os("ROUNDHOUSE_TEST_PANIC").is_some() {
            panic!("asked to by ROUNDHOUSE_TEST_PANIC");
        }
        let (cfg, cfg_error, active, deep, watch, remotes, started_mono) = {
            let mut st = lock.lock().unwrap();
            // An upgrade that replaced this binary, or another daemon replacing
            // our socket path, ends this daemon cleanly.
            if rh_core::paths::exe_replaced()
                || !rh_core::transport::owns_socket(
                    &rh_core::paths::socket_path(),
                    st.socket_id.0,
                    st.socket_id.1,
                )
            {
                retire(&mut st);
            }
            st.wake = false;
            let now_mtime = config_mtime();
            if now_mtime != mtime {
                mtime = now_mtime;
                let (cfg, err) = Config::load_over(&st.cfg);
                st.cfg = cfg;
                st.cfg_error = err;
            }
            (
                st.cfg.clone(),
                st.cfg_error.clone(),
                st.active(),
                st.deep > 0,
                st.session().is_some(),
                st.remotes.clone(),
                st.started_mono,
            )
        };

        collector.watch_audio = watch;
        let mut snap = collector.sample(active, deep, &cfg);
        let session = {
            let mut st = lock.lock().unwrap();
            let mono = st.mono();
            if cfg.session.auto {
                let rec = recording(&snap.audio, &cfg.session.cards);
                st.auto.update(rec, snap.now, mono);
            } else {
                st.auto = AutoSession::default();
            }
            st.session()
        };
        snap.session = session;
        snap.remotes = remotes;
        snap.limits = Some(rh_core::model::LampLimits::from_config(&cfg.lamp));
        let mono = started_mono.elapsed().as_secs_f64();
        snap.lamp = lamp.update_at(&snap, &cfg.lamp, mono);
        snap.config_error = cfg_error;
        let unreadable = rh_core::ack::unreadable_prefixes(&snap);
        {
            let mut st = lock.lock().unwrap();
            let mono = st.mono();
            if st.acks.apply(&mut snap.lamp, snap.now, mono, &unreadable) {
                if let Err(e) = st.acks.save(&rh_core::paths::acks_file()) {
                    eprintln!("rh: cannot save acknowledgements: {e}");
                }
            }
        }
        history.record(&snap);
        let bar = serde_json::to_string(&crate::bar::line(&snap, &cfg)).unwrap_or_default();
        let view = rh_core::remote::View::of(&snap);
        let lamp_sig = (
            view.host.name.clone(),
            view.lamp.clone(),
            view.session.clone(),
        );
        let (need_board, need_remote, need_lamp) = {
            let st = lock.lock().unwrap();
            (
                st.visible && !st.boards.is_empty(),
                !st.remote_boards.is_empty(),
                !st.lamps.is_empty() && st.last_lamp_sig.as_ref() != Some(&lamp_sig),
            )
        };
        // Serialized off `Mutex<State>`, only when a visible drawer, remote
        // viewer, or lamp subscriber actually needs it.
        let ev = (need_board || need_remote).then(|| {
            event_line(&Event::Snapshot {
                proto: rh_core::protocol::PROTO,
                snapshot: Box::new(snap.clone()),
            })
        });
        let lamp_ev = need_lamp.then(|| {
            let line = event_line(&Event::Lamp {
                proto: rh_core::protocol::PROTO,
                view: Box::new(view),
            });
            (lamp_sig, line)
        });
        let mut st = lock.lock().unwrap();
        st.trends.record(&snap);
        if trend_saved.elapsed() >= TREND_SAVE_EVERY {
            trend_saved = Instant::now();
            let t = st.trends.clone();
            std::thread::spawn(move || save_trends(&t));
        }
        st.snap = snap;
        st.snap_gen = st.snap_gen.wrapping_add(1);
        st.last_sample = Some(Instant::now());
        if deep || active {
            st.deep = st.deep.saturating_sub(1);
            st.deep_done += 1;
        }
        cv.notify_all();
        if let Some(ev) = ev {
            if st.visible {
                broadcast(&mut st.boards, &ev);
            }
            let had_remote = !st.remote_boards.is_empty();
            let left_remote = broadcast(&mut st.remote_boards, &ev);
            if had_remote && left_remote == 0 {
                cv.notify_all();
            }
        }
        {
            let State {
                last_lamp_sig,
                lamps,
                ..
            } = &mut *st;
            apply_lamp_broadcast(last_lamp_sig, lamps, lamp_ev);
        }
        if bar != st.bar_line || st.bar_sent.elapsed() >= BAR_KEEPALIVE {
            st.bar_line = bar.clone();
            st.bar_sent = Instant::now();
            broadcast(&mut st.bars, &bar);
        }
        // Sleep until the next tick, or until a local drawer or remote viewer opens or closes.
        let now_active = st.active();
        let every = if now_active { OPEN_EVERY } else { CLOSED_EVERY };
        let now = Instant::now();
        if now_active != was_active {
            due = now + every;
        } else if due <= now {
            due += every;
        }
        // Else something woke this sample early, and the tick is still due.
        if due < now {
            // Fell behind (a suspend, a slow share): start over from now.
            due = now + every;
        }
        was_active = now_active;
        let wait = if st.deep > 0 { DEEP_GAP } else { due - now };
        let _ = cv
            .wait_timeout_while(st, wait, |s| s.active() == was_active && !s.wake)
            .unwrap();
    }
}

pub fn run() -> anyhow::Result<i32> {
    let listener = match Listener::bind() {
        Ok(l) => l,
        Err(e) if e.is::<rh_core::transport::AlreadyRunning>() => {
            eprintln!("rh: {e}");
            return Ok(rh_core::transport::ALREADY_RUNNING);
        }
        Err(e) => return Err(e),
    };
    listener.cleanup_on_signal();
    let socket_id = listener.socket_id();
    STARTED.get_or_init(rh_core::now);
    let now_mono = Instant::now();
    let (cfg, cfg_error) = Config::load();
    if let Some(e) = &cfg_error {
        eprintln!("rh: {e}");
    }
    let shared: Shared = Arc::new((
        Mutex::new(State {
            cfg,
            cfg_error,
            snap: Snapshot::default(),
            snap_gen: 0,
            visible: false,
            boards: vec![],
            remote_boards: vec![],
            bars: vec![],
            lamps: vec![],
            last_lamp_sig: None,
            started_mono: now_mono,
            last_sample: None,
            bar_sent: now_mono,
            socket_id,
            bar_line: String::new(),
            pending: None,
            board_started: None,
            trends: rh_core::trend::Trends::load(&rh_core::trend::file(), rh_core::now()),
            session: load_session(),
            auto: AutoSession::default(),
            tcp_remotes: vec![],
            yard_remotes: vec![],
            remotes: vec![],
            focus: None,
            focus_cancel: None,
            acks: rh_core::ack::Acks::load(&rh_core::paths::acks_file()),
            wake: false,
            deep: 0,
            deep_done: 0,
        }),
        Condvar::new(),
    ));
    {
        let s = shared.clone();
        essential("sampler", move || sampler(s));
        let s = shared.clone();
        essential("remote", move || remote_watcher(s));
        let s = shared.clone();
        essential("watchdog", move || watchdog(s));
        let s = shared.clone();
        std::thread::spawn(move || crate::switchyard::watch_fleet(s));
        let listen = shared.0.lock().unwrap().cfg.remote.listen.clone();
        if let Some(l) = listen {
            match rh_core::remote::listen_addr(&l) {
                Ok(addr) => {
                    let s = shared.clone();
                    std::thread::spawn(move || remote_server(s, addr));
                }
                Err(e) => eprintln!("rh: {e}"),
            }
        }
    }
    eprintln!(
        "rh: listening on {}",
        rh_core::paths::socket_path().display()
    );
    loop {
        match listener.accept() {
            Ok(stream) => {
                let s = shared.clone();
                std::thread::spawn(move || handle(s, stream));
            }
            Err(e) => {
                eprintln!("rh: accept failed: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_sessions_follow_the_recording() {
        let mut a = AutoSession::default();
        a.update(true, 100.0, 0.0);
        assert!(a.on.as_ref().is_some_and(|s| s.auto && s.since == 100.0));
        a.update(false, 110.0, 10.0);
        assert!(a.on.is_some());
        a.update(true, 120.0, 20.0);
        a.update(false, 125.0, 25.0);
        assert!(a.on.is_some());
        // Wall clock stepping backwards does not stop release after AUTO_RELEASE monotonic seconds.
        a.update(false, 10.0, 55.0);
        assert!(a.on.is_none());
    }

    #[test]
    fn a_dismissed_session_waits_for_the_next_recording() {
        let mut a = AutoSession::default();
        a.update(true, 0.0, 0.0);
        a.on = None;
        a.dismissed = true;
        a.update(true, 5.0, 5.0);
        assert!(a.on.is_none());
        a.update(false, 6.0, 6.0);
        a.update(true, 7.0, 7.0);
        assert!(a.on.is_some());
    }

    #[test]
    fn only_listed_cards_start_a_session() {
        let mut audio = rh_core::model::Audio::default();
        audio.streams.push(rh_core::model::AudioStream {
            card: "Cam Link 4K".into(),
            capture: true,
            ..Default::default()
        });
        assert!(recording(&audio, &[]));
        assert!(!recording(&audio, &["Yeti X".into()]));
    }

    #[test]
    fn remotes_changed_suppresses_text_only_deltas_when_closed() {
        use rh_core::model::{Level, Reason, RemoteHost};
        let host = |detail: &str, key: &str, level: Level, rank: u64, tab: &str, text: &str| {
            vec![RemoteHost {
                name: "rime".into(),
                online: true,
                level,
                state: "up".into(),
                detail: detail.into(),
                reasons: vec![Reason {
                    level,
                    rank,
                    text: text.into(),
                    tab: tab.into(),
                    key: key.into(),
                }],
                ..Default::default()
            }]
        };
        let a = host("ok", "cpu.temp", Level::HeadsUp, 1, "machine", "CPU 83 C");
        let text_only = host("ok", "cpu.temp", Level::HeadsUp, 1, "machine", "CPU 84 C");
        assert!(!remotes_changed(&a, &text_only, false));
        assert!(remotes_changed(&a, &text_only, true));

        let detail_only = host("slow", "cpu.temp", Level::HeadsUp, 1, "machine", "CPU 83 C");
        assert!(!remotes_changed(&a, &detail_only, false));
        assert!(remotes_changed(&a, &detail_only, true));

        let level_change = host("ok", "cpu.temp", Level::Act, 1, "machine", "CPU 83 C");
        assert!(remotes_changed(&a, &level_change, false));

        let key_change = host("ok", "gpu.temp", Level::HeadsUp, 1, "machine", "CPU 83 C");
        assert!(remotes_changed(&a, &key_change, false));

        let rank_change = host("ok", "cpu.temp", Level::HeadsUp, 2, "machine", "CPU 83 C");
        assert!(remotes_changed(&a, &rank_change, false));

        let tab_change = host("ok", "cpu.temp", Level::HeadsUp, 1, "storage", "CPU 83 C");
        assert!(remotes_changed(&a, &tab_change, false));

        // Legacy keyless reasons identify themselves by text.
        let legacy_a = host("ok", "", Level::HeadsUp, 0, "machine", "disk full");
        let legacy_b = host("ok", "", Level::HeadsUp, 0, "machine", "cpu hot");
        assert!(remotes_changed(&legacy_a, &legacy_b, false));
    }

    #[test]
    fn last_lamp_sig_updates_only_on_delivered_broadcast() {
        let sig = |name: &str| {
            (
                name.to_string(),
                rh_core::model::Lamp::default(),
                None::<rh_core::model::Session>,
            )
        };
        let (tx, rx) = sync_channel::<Arc<str>>(2);
        let live = Sub {
            id: 1,
            tx,
            writer: std::thread::spawn(|| {}),
        };
        let mut lamps = vec![live];
        let mut last = Some(sig("old"));

        // `lamp_ev == None` with active subscribers leaves `last_lamp_sig` untouched.
        apply_lamp_broadcast(&mut last, &mut lamps, None);
        assert_eq!(last.as_ref().map(|s| s.0.as_str()), Some("old"));

        // Successful broadcast advances `last_lamp_sig`.
        apply_lamp_broadcast(&mut last, &mut lamps, Some((sig("new"), "{}".into())));
        assert_eq!(last.as_ref().map(|s| s.0.as_str()), Some("new"));
        assert_eq!(rx.try_recv().ok().as_deref(), Some("{}"));

        // Disconnected last subscriber clears `last_lamp_sig`.
        drop(rx);
        apply_lamp_broadcast(&mut last, &mut lamps, Some((sig("gone"), "{}".into())));
        assert!(lamps.is_empty());
        assert!(last.is_none());

        // Empty subscriber list with `lamp_ev == None` clears any stale signature.
        last = Some(sig("stale"));
        apply_lamp_broadcast(&mut last, &mut lamps, None);
        assert!(last.is_none());
    }
}
