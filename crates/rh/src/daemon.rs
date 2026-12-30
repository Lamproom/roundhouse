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
use rh_core::model::{RemoteHost, Snapshot};
use rh_core::protocol::{
    Event, LampEventRef, Reply, Request, SnapshotEventRef, SnapshotReplyRef, SubKind,
};
use rh_core::transport::{Listener, Stream};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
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

type BoardWaiter = std::sync::mpsc::Sender<Option<std::process::ExitStatus>>;

pub(crate) struct State {
    pub(crate) cfg: Arc<Config>,
    cfg_error: Option<Arc<str>>,
    snap: Arc<Snapshot>,
    /// Monotonic counter bumped whenever `snap` is replaced or mutated.
    snap_gen: u64,
    /// Pre-framed snapshot event matching `snap_gen`.
    snap_frame: Option<(u64, Arc<[u8]>)>,
    visible: bool,
    pub(crate) boards: Vec<Sub>,
    remote_boards: Vec<Sub>,
    bars: Vec<Sub>,
    lamps: Vec<Sub>,
    /// Waiters blocked in `board_verdict`, woken when a board connects or exits.
    board_waiters: Vec<BoardWaiter>,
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
    pub(crate) tcp_remotes: Arc<[RemoteHost]>,
    /// Switchyard-discovered peers (`yard.sock`).
    pub(crate) yard_remotes: Arc<[RemoteHost]>,
    /// Merged view of `tcp_remotes` and `yard_remotes` (manual TCP wins).
    pub(crate) remotes: Arc<[RemoteHost]>,
    /// Currently focused remote host in the drawer, and its watch cancel handle.
    pub(crate) focus: Option<String>,
    focus_cancel: Option<crate::switchyard::FocusHandle>,
    bar_line: Arc<[u8]>,
    /// A show the drawer has not received yet because it is still starting.
    pending: Option<Event>,
    board_started: Option<Instant>,
    /// The tab the drawer shows, when it says.
    tab: Option<String>,
    /// Tablet's daemon answers on its socket.
    pub(crate) tablet: bool,
    /// A day of the vital signs, a point a minute, for the drawer's chart.
    trends: rh_core::trend::Trends,
    /// Rolling 7-day per-cgroup/process I/O write totals.
    io_history: rh_core::collect::io::IoHistory,
}

pub(crate) struct SharedData {
    pub(crate) state: Mutex<State>,
    pub(crate) sampler_cv: Condvar,
    pub(crate) sample_done_cv: Condvar,
    pub(crate) cfg_cv: Condvar,
    pub(crate) cfg_gen: AtomicU64,
    last_sample_ms: AtomicU64,
    started_mono: Instant,
}

impl SharedData {
    pub(crate) fn mark_sample(&self) {
        let ms = self.started_mono.elapsed().as_millis() as u64;
        self.last_sample_ms
            .store(ms.saturating_add(1), Ordering::Release);
    }

    fn stalled(&self) -> bool {
        let ms = self.last_sample_ms.load(Ordering::Acquire);
        let now_ms = self.started_mono.elapsed().as_millis() as u64;
        let last_ms = if ms == 0 { 0 } else { ms - 1 };
        now_ms.saturating_sub(last_ms) > SAMPLE_STALE.as_millis() as u64
    }
}

/// When this daemon started, for `ping`.
static STARTED: std::sync::OnceLock<f64> = std::sync::OnceLock::new();

pub(crate) type Shared = Arc<SharedData>;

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
    /// Seconds that wall-clock steps do not move and that still pass while
    /// the machine sleeps, so an acknowledgement for a day lasts a day.
    fn mono(&self) -> f64 {
        match rh_core::collect::uptime_secs() {
            up if up > 0.0 => up,
            _ => self.started_mono.elapsed().as_secs_f64(),
        }
    }

    /// The session in effect: one started by hand wins.
    fn session(&self) -> Option<rh_core::model::Session> {
        self.session.or(self.auto.on)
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

/// Writes one already-newline-terminated JSON frame in a single syscall.
fn send_frame(s: &mut Stream, frame: &[u8]) -> bool {
    s.write_all(frame).is_ok()
}

fn frame_json<T: serde::Serialize>(v: &T) -> Arc<[u8]> {
    let mut b = serde_json::to_vec(v).unwrap_or_default();
    b.push(b'\n');
    b.into()
}

/// A subscriber: the queue its writer thread drains.
pub(crate) struct Sub {
    id: u64,
    tx: SyncSender<Arc<[u8]>>,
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
fn subscriber(mut stream: Stream, first: Vec<Arc<[u8]>>) -> Option<Sub> {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let (tx, rx) = sync_channel::<Arc<[u8]>>(QUEUE);
    for frame in first {
        tx.try_send(frame).ok()?;
    }
    let writer = std::thread::spawn(move || {
        for frame in rx {
            if !send_frame(&mut stream, &frame) {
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
fn drop_board(st: &mut State, cv: &Condvar, cfg_cv: &Condvar, id: u64) {
    st.boards.retain(|s| s.id != id);
    if st.boards.is_empty() {
        clear_focus(st);
        if st.visible {
            st.visible = false;
            cv.notify_all();
            cfg_cv.notify_all();
        }
    }
}

pub(crate) fn broadcast_event(subs: &mut Vec<Sub>, ev: &Event) {
    if !subs.is_empty() {
        broadcast(subs, &event_frame(ev));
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
            || a.unseen != b.unseen
            || a.sleeps != b.sleeps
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
        let mut st = shared.state.lock().unwrap();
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

/// Queues a pre-framed JSON line for every subscriber without blocking, and
/// drops the ones that went away. A subscriber whose queue is full skips this
/// frame. Returns how many are still subscribed.
pub(crate) fn broadcast(subs: &mut Vec<Sub>, frame: &Arc<[u8]>) -> usize {
    subs.retain(|s| {
        !matches!(
            s.tx.try_send(frame.clone()),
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

fn save_trends_locked(
    t: &rh_core::trend::Trends,
    io: &rh_core::collect::io::IoHistory,
) -> std::sync::MutexGuard<'static, ()> {
    static SAVE_LOCK: Mutex<()> = Mutex::new(());
    let g = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = t.save(&rh_core::trend::file()) {
        eprintln!("rh: cannot save the trend: {e}");
    }
    if let Err(e) = io.save(&rh_core::paths::io_totals_file()) {
        eprintln!("rh: cannot save io totals: {e}");
    }
    g
}

fn save_trends(t: &rh_core::trend::Trends, io: &rh_core::collect::io::IoHistory) {
    let _g = save_trends_locked(t, io);
}

fn retire_with(st: &mut State, code: i32) -> ! {
    // Hold SAVE_LOCK until exit so a concurrent periodic save cannot overwrite
    // trend.json / io-totals.json with an older clone or leave a temp file.
    let _save_guard = save_trends_locked(&st.trends, &st.io_history);
    let quit = event_frame(&Event::Quit);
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

pub(crate) fn event_frame(e: &Event) -> Arc<[u8]> {
    frame_json(e)
}

fn load_acks() -> rh_core::ack::Acks {
    let mut acks = rh_core::ack::Acks::load(&rh_core::paths::acks_file());
    let up = rh_core::collect::uptime_secs();
    if up > 0.0 {
        acks.forget_counts_from_before(rh_core::now() - up);
    }
    acks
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

/// How a drawer that just started ended, or `None` once it connected.
type Ended = std::sync::mpsc::Receiver<Option<std::process::ExitStatus>>;

/// How long a click waits to hear that the drawer it started gave up (a
/// missing library, no display).
const BOARD_GRACE: Duration = Duration::from_millis(400);

/// Starts `rh-board` (see `paths::board`).
fn spawn_board(tx: BoardWaiter) -> Result<(), String> {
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
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            let _ = tx.send(Some(status));
        }
    });
    Ok(())
}

/// Waits a moment to see whether a drawer that just started gave up (or
/// returns immediately once it connects), and says why a click did nothing if
/// it failed.
fn board_verdict(shared: &Shared, started: Result<Option<Ended>, String>) -> Reply {
    let why = match started {
        Ok(None) => return Reply::ok(),
        Ok(Some(ended)) => match ended.recv_timeout(BOARD_GRACE) {
            Ok(Some(status)) if !status.success() => {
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
            // Connected (Ok(None)), still running, or a stand-in that ended well.
            _ => return Reply::ok(),
        },
        Err(why) => why,
    };
    eprintln!("rh: {why}");
    // The next click tries again at once.
    let mut st = shared.state.lock().unwrap();
    st.board_started = None;
    st.pending = None;
    st.board_waiters.clear();
    Reply::err(why)
}

/// Updates `last_lamp_sig` strictly from what was actually delivered to lamp
/// subscribers, clearing it whenever no lamp subscriber remains.
fn apply_lamp_broadcast(
    last_lamp_sig: &mut Option<LampSig>,
    lamps: &mut Vec<Sub>,
    lamp_ev: Option<(LampSig, Arc<[u8]>)>,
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
    let lock = &shared.state;
    let is_show = matches!(ev, Event::Show { .. } | Event::Toggle { .. });
    let initial = {
        let st = lock.lock().unwrap();
        if st.boards.is_empty() {
            None
        } else if !st.visible && st.last_sample.is_some() && is_show {
            let cached = st
                .snap_frame
                .as_ref()
                .filter(|(g, _)| *g == st.snap_gen)
                .map(|(_, f)| f.clone());
            Some((st.snap_gen, cached, Some(st.snap.clone())))
        } else {
            Some((st.snap_gen, None, None))
        }
    };
    if let Some((mut gen, mut snap_frame, mut snap_opt)) = initial {
        let ev_frame = event_frame(&ev);
        if snap_frame.is_none() {
            if let Some(s) = snap_opt.take() {
                snap_frame = Some(frame_json(&SnapshotEventRef {
                    event: "snapshot",
                    proto: rh_core::protocol::PROTO,
                    snapshot: &s,
                }));
            }
        }
        for attempt in 0..2 {
            let retry = {
                let mut st = lock.lock().unwrap();
                if st.boards.is_empty() {
                    None
                } else if !st.visible && is_show && st.last_sample.is_some() && st.snap_gen != gen {
                    if attempt == 0 {
                        let cached = st
                            .snap_frame
                            .as_ref()
                            .filter(|(g, _)| *g == st.snap_gen)
                            .map(|(_, f)| f.clone());
                        Some((st.snap_gen, cached, st.snap.clone()))
                    } else {
                        // A newer snapshot landed again; skip the stale line.
                        if broadcast(&mut st.boards, &ev_frame) > 0 {
                            return Ok(None);
                        }
                        None
                    }
                } else {
                    if !st.visible {
                        if let Some(frame) = &snap_frame {
                            if st.snap_gen == gen && st.snap_frame.is_none() {
                                st.snap_frame = Some((gen, frame.clone()));
                            }
                            broadcast(&mut st.boards, frame);
                        }
                    }
                    if broadcast(&mut st.boards, &ev_frame) > 0 {
                        return Ok(None);
                    }
                    None
                }
            };
            match retry {
                Some((fresh_gen, cached, fresh_snap)) => {
                    gen = fresh_gen;
                    snap_frame = Some(cached.unwrap_or_else(|| {
                        frame_json(&SnapshotEventRef {
                            event: "snapshot",
                            proto: rh_core::protocol::PROTO,
                            snapshot: &fresh_snap,
                        })
                    }));
                }
                None => break,
            }
        }
    }
    let mut st = lock.lock().unwrap();
    if !st.boards.is_empty() {
        let frame = event_frame(&ev);
        if broadcast(&mut st.boards, &frame) > 0 {
            return Ok(None);
        }
    }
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
        let (tx, rx) = std::sync::mpsc::channel();
        st.board_waiters.push(tx.clone());
        drop(st);
        spawn_board(tx)?;
        return Ok(Some(rx));
    }
    Ok(None)
}

fn handle(shared: Shared, stream: Stream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut writer = stream;
    let _ = writer.set_write_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(read_half);
    let mut line = String::with_capacity(256);
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_frame(
                    &mut writer,
                    &frame_json(&Reply::err(format!("bad request: {e}"))),
                );
                continue;
            }
        };
        let lock = &shared.state;
        let cv = &shared.sampler_cv;
        let done_cv = &shared.sample_done_cv;
        let mut pre_encoded: Option<Arc<[u8]>> = None;
        let reply = match req {
            Request::Ping => {
                let stale = rh_core::paths::exe_replaced();
                let st = lock.lock().unwrap();
                Reply {
                    version: Some(env!("CARGO_PKG_VERSION").into()),
                    pid: Some(std::process::id()),
                    proto: Some(rh_core::protocol::PROTO),
                    started: Some(*STARTED.get_or_init(rh_core::now)),
                    stale,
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
            Request::SmartHistory { host } => {
                if let Some(h) = host {
                    let sock = {
                        let st = lock.lock().unwrap();
                        crate::switchyard::socket_path(&st.cfg)
                    };
                    match sock {
                        Some(sock) => match crate::switchyard::call_peer(
                            &sock,
                            &h,
                            &Request::SmartHistory { host: None },
                            Duration::from_secs(10),
                        ) {
                            Ok(r) => r,
                            Err(e) => Reply::err(e),
                        },
                        None => Reply::err("Switchyard socket is not available"),
                    }
                } else {
                    let hist =
                        rh_core::smart::SmartHistory::load(&rh_core::paths::smart_history_file());
                    Reply {
                        smart_history: Some(hist),
                        ..Reply::ok()
                    }
                }
            }
            Request::Quit => {
                let _ = send_frame(&mut writer, &frame_json(&Reply::ok()));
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
                    let snap_opt = {
                        let mut st = lock.lock().unwrap();
                        if full && !st.active() {
                            st = full_sample(st, cv, done_cv);
                        } else if st.last_sample.is_none() {
                            st = done_cv
                                .wait_timeout_while(st, Duration::from_secs(3), |s| {
                                    s.last_sample.is_none()
                                })
                                .unwrap()
                                .0;
                        }
                        if st.last_sample.is_none_or(|t| t.elapsed() > SAMPLE_STALE) {
                            None
                        } else {
                            Some(st.snap.clone())
                        }
                    };
                    match snap_opt {
                        None => Reply::err("no fresh sample available"),
                        Some(snap) => {
                            pre_encoded = Some(frame_json(&SnapshotReplyRef {
                                ok: true,
                                snapshot: &snap,
                            }));
                            Reply::ok()
                        }
                    }
                }
            }
            Request::Subscribe { kind } => {
                match kind {
                    SubKind::Board => {
                        let (snap_gen, cached, snap) = {
                            // Before the first sample there is nothing true
                            // to show, so wait for it.
                            let st = done_cv
                                .wait_timeout_while(
                                    lock.lock().unwrap(),
                                    Duration::from_secs(3),
                                    |s| s.last_sample.is_none(),
                                )
                                .unwrap()
                                .0;
                            let cached = st
                                .snap_frame
                                .as_ref()
                                .filter(|(g, _)| *g == st.snap_gen)
                                .map(|(_, f)| f.clone());
                            let snap = st.last_sample.is_some().then(|| st.snap.clone());
                            (st.snap_gen, cached, snap)
                        };
                        let snap_frame = snap.map(|snap| {
                            cached.unwrap_or_else(|| {
                                frame_json(&SnapshotEventRef {
                                    event: "snapshot",
                                    proto: rh_core::protocol::PROTO,
                                    snapshot: &snap,
                                })
                            })
                        });
                        let mut st = lock.lock().unwrap();
                        if st.snap_gen == snap_gen && st.snap_frame.is_none() {
                            st.snap_frame = snap_frame.clone().map(|f| (snap_gen, f));
                        }
                        let mut first: Vec<Arc<[u8]>> = snap_frame.into_iter().collect();
                        if let Some(p) = st.pending.take() {
                            first.push(event_frame(&p));
                        }
                        let Some(sub) = subscriber(writer, first) else {
                            return;
                        };
                        let id = sub.id;
                        st.boards.push(sub);
                        for w in st.board_waiters.drain(..) {
                            let _ = w.send(None);
                        }
                        drop(st);
                        // A drawer sends nothing more here; its end closing
                        // is how it is known to be gone before the next
                        // snapshot fails to reach it.
                        let mut raw = reader.into_inner();
                        let mut sink = [0u8; 64];
                        loop {
                            match raw.read(&mut sink) {
                                Ok(0) => break,
                                Ok(_) => continue,
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => break,
                            }
                        }
                        drop_board(&mut lock.lock().unwrap(), cv, &shared.cfg_cv, id);
                        return;
                    }
                    SubKind::Bar => {
                        let mut st = lock.lock().unwrap();
                        let first: Vec<Arc<[u8]>> = if st.bar_line.is_empty() {
                            st.wake = true;
                            cv.notify_all();
                            vec![]
                        } else {
                            vec![st.bar_line.clone()]
                        };
                        if let Some(sub) = subscriber(writer, first) {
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
                        let first: Vec<Arc<[u8]>> = view
                            .map(|view| {
                                frame_json(&LampEventRef {
                                    event: "lamp",
                                    proto: rh_core::protocol::PROTO,
                                    view: &view,
                                })
                            })
                            .into_iter()
                            .collect();
                        let mut st = lock.lock().unwrap();
                        if let Some(sub) = subscriber(writer, first) {
                            st.lamps.push(sub);
                            if st.snap_gen != snap_gen {
                                st.last_lamp_sig = None;
                                st.wake = true;
                                cv.notify_all();
                            }
                        }
                    }
                    SubKind::RemoteBoard => {
                        let (snap_gen, cached, snap_opt) = {
                            let st = lock.lock().unwrap();
                            let cached = st
                                .snap_frame
                                .as_ref()
                                .filter(|(g, _)| *g == st.snap_gen)
                                .map(|(_, f)| f.clone());
                            (
                                st.snap_gen,
                                cached,
                                st.last_sample.is_some().then(|| st.snap.clone()),
                            )
                        };
                        let mut cache_frame: Option<(u64, Arc<[u8]>)> = None;
                        let first: Vec<Arc<[u8]>> = snap_opt
                            .map(|snap| match cached {
                                Some(f) => f,
                                None => {
                                    let f = frame_json(&SnapshotEventRef {
                                        event: "snapshot",
                                        proto: rh_core::protocol::PROTO,
                                        snapshot: &snap,
                                    });
                                    cache_frame = Some((snap_gen, f.clone()));
                                    f
                                }
                            })
                            .into_iter()
                            .collect();
                        let Some(sub) = subscriber(writer, first) else {
                            return;
                        };
                        let id = sub.id;
                        {
                            let mut st = lock.lock().unwrap();
                            if let Some((gen, f)) = cache_frame {
                                if st.snap_gen == gen && st.snap_frame.is_none() {
                                    st.snap_frame = Some((gen, f));
                                }
                            }
                            let was_active = st.active();
                            st.remote_boards.push(sub);
                            if !was_active {
                                st.wake = true;
                                cv.notify_all();
                            }
                        }
                        let mut raw = reader.into_inner();
                        let mut sink = [0u8; 64];
                        loop {
                            match raw.read(&mut sink) {
                                Ok(0) => break,
                                Ok(_) => continue,
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => break,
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
                let hide = event_frame(&Event::Hide);
                let mut st = lock.lock().unwrap();
                st.pending = None;
                broadcast(&mut st.boards, &hide);
                Reply::ok()
            }
            Request::Session { on } => {
                let snap = {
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
                    let mut snap = (*st.snap).clone();
                    snap.session = st.session();
                    snap
                };
                pre_encoded = Some(frame_json(&SnapshotReplyRef {
                    ok: true,
                    snapshot: &snap,
                }));
                Reply::ok()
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
                        acks_changed(st, cv, prev, wall, mono, &mut pre_encoded)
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
                    acks_changed(st, cv, prev, wall, mono, &mut pre_encoded)
                } else {
                    Reply::err(format!("`{key}` is not acknowledged"))
                }
            }
            Request::BoardVisible { visible, tab } => {
                let mut st = lock.lock().unwrap();
                let changed = st.visible != visible;
                st.visible = visible;
                if visible && st.tab != tab {
                    // The new tab's lists are up to a few seconds old.
                    st.tab = tab;
                    st.wake = true;
                    cv.notify_all();
                }
                if !visible {
                    clear_focus(&mut st);
                }
                if changed {
                    cv.notify_all();
                    shared.cfg_cv.notify_all();
                }
                Reply::ok()
            }
        };
        let frame = pre_encoded.unwrap_or_else(|| frame_json(&reply));
        if !send_frame(&mut writer, &frame) {
            return;
        }
    }
}

/// Saves the acknowledgements under `Mutex<State>` (so memory and disk stay
/// atomic on write error), updates the latest snapshot, wakes the sampler, and
/// encodes the reply JSON after releasing the lock.
fn acks_changed(
    mut st: std::sync::MutexGuard<'_, State>,
    cv: &Condvar,
    prev: rh_core::ack::Acks,
    wall: f64,
    mono: f64,
    pre_encoded: &mut Option<Arc<[u8]>>,
) -> Reply {
    if let Err(e) = st.acks.save(&rh_core::paths::acks_file()) {
        st.acks = prev;
        return Reply::err(format!("cannot save acknowledgement: {e}"));
    }
    let State {
        acks,
        snap,
        snap_gen,
        snap_frame,
        ..
    } = &mut *st;
    let snap_mut = Arc::make_mut(snap);
    let mut lamp = std::mem::take(&mut snap_mut.lamp);
    acks.apply_with_snapshot(&mut lamp, wall, mono, snap_mut);
    snap_mut.lamp = lamp;
    *snap_gen = snap_gen.wrapping_add(1);
    *snap_frame = None;
    let snap_arc = snap.clone();
    st.wake = true;
    cv.notify_all();
    drop(st);
    *pre_encoded = Some(frame_json(&SnapshotReplyRef {
        ok: true,
        snapshot: &snap_arc,
    }));
    Reply::ok()
}

/// Rates are the difference between two samples, so a full snapshot takes
/// two deep ones, this far apart.
const DEEP_GAP: Duration = Duration::from_millis(400);

/// Has the sampler take the two deep samples a full snapshot needs and waits
/// for them, for at most 3 s.
fn full_sample<'a>(
    mut st: std::sync::MutexGuard<'a, State>,
    sampler_cv: &Condvar,
    done_cv: &Condvar,
) -> std::sync::MutexGuard<'a, State> {
    let want = st.deep_done + 2;
    st.deep = 2;
    st.wake = true;
    sampler_cv.notify_all();
    done_cv
        .wait_timeout_while(st, Duration::from_secs(3), |s| s.deep_done < want)
        .unwrap()
        .0
}

/// Asks each machine in `remote.hosts` for its lamp, every 5 s while the
/// drawer is open or a host is not answering, and every 15 s otherwise.
/// Parks on `cfg_cv` when `remote.hosts` is empty.
fn remote_watcher(shared: Shared) {
    let lock = &shared.state;
    let cv = &shared.sampler_cv;
    let cfg_cv = &shared.cfg_cv;
    let mut tracker = rh_core::remote::RemoteTracker::default();
    let started = Instant::now();
    loop {
        let (cfg, cfg_gen, visible, prev) = {
            let mut st = lock.lock().unwrap();
            loop {
                if !st.cfg.remote.hosts.is_empty() {
                    break (
                        st.cfg.clone(),
                        shared.cfg_gen.load(Ordering::Acquire),
                        st.visible,
                        st.tcp_remotes.clone(),
                    );
                }
                if !st.tcp_remotes.is_empty() {
                    st.tcp_remotes = Arc::from([]);
                    let merged: Arc<[RemoteHost]> =
                        crate::switchyard::merge_remotes(&st.tcp_remotes, &st.yard_remotes).into();
                    let changed = remotes_changed(&st.remotes, &merged, st.active());
                    st.remotes = merged;
                    if changed {
                        st.wake = true;
                        cv.notify_all();
                    }
                }
                tracker.prune(&[]);
                let g = shared.cfg_gen.load(Ordering::Acquire);
                st = cfg_cv
                    .wait_while(st, |_| shared.cfg_gen.load(Ordering::Acquire) == g)
                    .unwrap();
            }
        };
        let hosts = &cfg.remote.hosts;
        tracker.prune(hosts);
        let answers = rh_core::remote::ask_all_status(hosts);
        let wall = rh_core::now();
        let mono = started.elapsed().as_secs_f64();
        let remotes: Arc<[RemoteHost]> = hosts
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
        if shared.cfg_gen.load(Ordering::Acquire) != cfg_gen {
            continue;
        }
        // A host that changed state is news: sample now, not at the next tick.
        st.tcp_remotes = remotes;
        let merged: Arc<[RemoteHost]> =
            crate::switchyard::merge_remotes(&st.tcp_remotes, &st.yard_remotes).into();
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
        let _ = cfg_cv
            .wait_timeout_while(st, every, |s| {
                s.visible == visible && shared.cfg_gen.load(Ordering::Acquire) == cfg_gen
            })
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
            let st = shared.state.lock().unwrap();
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
    loop {
        std::thread::sleep(Duration::from_secs(5));
        if shared.stalled() {
            let mut st = shared.state.lock().unwrap();
            if shared.stalled() {
                eprintln!(
                    "rh: sampler has not finished a sample in {}s; exiting",
                    SAMPLE_STALE.as_secs()
                );
                retire_with(&mut st, PANICKED);
            }
        }
    }
}

fn sampler(shared: Shared) {
    let mut collector = Collector::new();
    let mut mtime = config_mtime();
    let mut lamp = rh_core::lamp::LampState::new();
    let mut history = rh_core::history::Recorder::new();
    let mut trend_saved = Instant::now();
    let socket_path = rh_core::paths::socket_path();
    let lock = &shared.state;
    let cv = &shared.sampler_cv;
    let done_cv = &shared.sample_done_cv;
    // Ticks keep a fixed rate: the next one is due an interval after the
    // last was due, not an interval after the work finished.
    let mut due = Instant::now();
    let mut was_active = false;
    loop {
        // Tests make the sampler panic, to see that the daemon goes with it.
        if cfg!(debug_assertions) && std::env::var_os("ROUNDHOUSE_TEST_PANIC").is_some() {
            panic!("asked to by ROUNDHOUSE_TEST_PANIC");
        }
        // Check binary replacement, socket ownership, and config mtime off Mutex<State>.
        let replaced = rh_core::paths::exe_replaced();
        let now_mtime = config_mtime();
        let (cfg, cfg_error, active, deep, watch, remotes, started_mono, socket_id, tab, tablet) = {
            let mut st = lock.lock().unwrap();
            st.wake = false;
            (
                st.cfg.clone(),
                st.cfg_error.clone(),
                st.active(),
                st.deep > 0,
                st.session().is_some(),
                st.remotes.clone(),
                st.started_mono,
                st.socket_id,
                // `rh status` and a remote viewer read every tab.
                st.tab
                    .clone()
                    .filter(|_| st.deep == 0 && st.remote_boards.is_empty()),
                st.tablet,
            )
        };
        if replaced || !rh_core::transport::owns_socket(&socket_path, socket_id.0, socket_id.1) {
            retire(&mut lock.lock().unwrap());
        }
        let (cfg, cfg_error) = if now_mtime != mtime {
            mtime = now_mtime;
            let (new_cfg, new_err) = Config::load_over(&cfg);
            let new_cfg = Arc::new(new_cfg);
            let new_err: Option<Arc<str>> = new_err.map(Into::into);
            let mut st = lock.lock().unwrap();
            st.cfg = new_cfg.clone();
            st.cfg_error = new_err.clone();
            shared.cfg_gen.fetch_add(1, Ordering::Release);
            shared.cfg_cv.notify_all();
            (new_cfg, new_err)
        } else {
            (cfg, cfg_error)
        };

        collector.watch_audio = watch;
        let mut snap = collector.sample(active, deep, tab.as_deref(), &cfg);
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
        snap.remotes = remotes.to_vec();
        snap.tablet = tablet;
        snap.limits = Some(rh_core::model::LampLimits::from_config(&cfg.lamp));
        let mono = started_mono.elapsed().as_secs_f64();
        snap.lamp = lamp.update_at(&snap, &cfg.lamp, mono);
        snap.config_error = cfg_error.as_deref().map(String::from);
        {
            let mut st = lock.lock().unwrap();
            let mono = st.mono();
            let mut l = std::mem::take(&mut snap.lamp);
            let changed = st.acks.apply_with_snapshot(&mut l, snap.now, mono, &snap);
            snap.lamp = l;
            if changed {
                if let Err(e) = st.acks.save(&rh_core::paths::acks_file()) {
                    eprintln!("rh: cannot save acknowledgements: {e}");
                }
            }
        }
        let settle = 5.0 + f64::from(cfg.lamp.attack.max(cfg.lamp.sustain).max(15.0));
        history.record(&snap, mono < settle);
        let (need_board, need_remote, need_lamp, need_bar, last_lamp_sig) = {
            let st = lock.lock().unwrap();
            (
                st.visible && !st.boards.is_empty(),
                !st.remote_boards.is_empty(),
                !st.lamps.is_empty(),
                !st.bars.is_empty(),
                st.last_lamp_sig.clone(),
            )
        };
        let bar = need_bar.then(|| frame_json(&crate::bar::line(&snap, &cfg)));
        let lamp_ev = if need_lamp {
            let view = rh_core::remote::View::of(&snap);
            let lamp_sig = (view.host.name.clone(), view.lamp.clone(), view.session);
            (last_lamp_sig.as_ref() != Some(&lamp_sig)).then(|| {
                let frame = frame_json(&LampEventRef {
                    event: "lamp",
                    proto: rh_core::protocol::PROTO,
                    view: &view,
                });
                (lamp_sig, frame)
            })
        } else {
            None
        };
        // Serialized off `Mutex<State>`, only when a visible drawer or remote
        // viewer actually needs it.
        let ev = (need_board || need_remote).then(|| {
            frame_json(&SnapshotEventRef {
                event: "snapshot",
                proto: rh_core::protocol::PROTO,
                snapshot: &snap,
            })
        });
        let snap_arc = Arc::new(snap);
        let mut st = lock.lock().unwrap();
        if (!need_lamp && !st.lamps.is_empty())
            || (!need_bar && !st.bars.is_empty())
            || (st.active() && !active)
            || (!(need_board || need_remote)
                && ((st.visible && !st.boards.is_empty()) || !st.remote_boards.is_empty()))
        {
            st.wake = true;
        }
        st.trends.record(&snap_arc);
        if let Some(io_hist) = collector.take_dirty_io_history() {
            st.io_history = io_hist;
        }
        if trend_saved.elapsed() >= TREND_SAVE_EVERY {
            trend_saved = Instant::now();
            let t = st.trends.clone();
            let io_h = st.io_history.clone();
            std::thread::spawn(move || save_trends(&t, &io_h));
        }
        st.snap = snap_arc;
        st.snap_gen = st.snap_gen.wrapping_add(1);
        let snap_gen = st.snap_gen;
        st.snap_frame = ev.as_ref().map(|f| (snap_gen, f.clone()));
        st.last_sample = Some(Instant::now());
        shared.mark_sample();
        if deep || active {
            st.deep = st.deep.saturating_sub(1);
            st.deep_done += 1;
        }
        done_cv.notify_all();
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
        if let Some(bar) = bar {
            if bar != st.bar_line || st.bar_sent.elapsed() >= BAR_KEEPALIVE {
                st.bar_line = bar.clone();
                st.bar_sent = Instant::now();
                broadcast(&mut st.bars, &bar);
            }
        } else if st.bars.is_empty() && !st.bar_line.is_empty() {
            st.bar_line = Arc::from([]);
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
    // Set up before anything slow: whoever saw the socket may already want us
    // gone.
    let for_signal: Arc<std::sync::OnceLock<Shared>> = Arc::default();
    {
        let s = for_signal.clone();
        listener.cleanup_on_signal(move || {
            let Some(s) = s.get() else { return };
            let (trends, io_history) = {
                let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.trends.clone(), st.io_history.clone())
            };
            // Kept until the exit, so a save under way cannot land after it.
            std::mem::forget(save_trends_locked(&trends, &io_history));
        });
    }
    let socket_id = listener.socket_id();
    STARTED.get_or_init(rh_core::now);
    let now_mono = Instant::now();
    let (cfg, cfg_error) = Config::load();
    if let Some(e) = &cfg_error {
        eprintln!("rh: {e}");
    }
    let listen = cfg.remote.listen.clone();
    let shared: Shared = Arc::new(SharedData {
        state: Mutex::new(State {
            cfg: Arc::new(cfg),
            cfg_error: cfg_error.map(Into::into),
            snap: Arc::new(Snapshot::default()),
            snap_gen: 0,
            snap_frame: None,
            visible: false,
            boards: vec![],
            remote_boards: vec![],
            bars: vec![],
            lamps: vec![],
            board_waiters: vec![],
            last_lamp_sig: None,
            started_mono: now_mono,
            last_sample: None,
            bar_sent: now_mono,
            socket_id,
            bar_line: Arc::from([]),
            pending: None,
            board_started: None,
            trends: rh_core::trend::Trends::load(&rh_core::trend::file(), rh_core::now()),
            io_history: rh_core::collect::io::IoHistory::load(
                &rh_core::paths::io_totals_file(),
                rh_core::now(),
            ),
            session: load_session(),
            auto: AutoSession::default(),
            tcp_remotes: Arc::from([]),
            yard_remotes: Arc::from([]),
            remotes: Arc::from([]),
            focus: None,
            focus_cancel: None,
            acks: load_acks(),
            tab: None,
            tablet: false,
            wake: false,
            deep: 0,
            deep_done: 0,
        }),
        sampler_cv: Condvar::new(),
        sample_done_cv: Condvar::new(),
        cfg_cv: Condvar::new(),
        cfg_gen: AtomicU64::new(0),
        last_sample_ms: AtomicU64::new(0),
        started_mono: now_mono,
    });
    let _ = for_signal.set(shared.clone());
    {
        let s = shared.clone();
        essential("sampler", move || sampler(s));
        let s = shared.clone();
        essential("remote", move || remote_watcher(s));
        let s = shared.clone();
        essential("watchdog", move || watchdog(s));
        let s = shared.clone();
        std::thread::spawn(move || crate::switchyard::watch_fleet(s));
        #[cfg(unix)]
        {
            let s = shared.clone();
            std::thread::spawn(move || crate::tablet::watch(s));
        }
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
        let (tx, rx) = sync_channel::<Arc<[u8]>>(2);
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
        let frame: Arc<[u8]> = Arc::from(&b"{}"[..]);
        apply_lamp_broadcast(&mut last, &mut lamps, Some((sig("new"), frame.clone())));
        assert_eq!(last.as_ref().map(|s| s.0.as_str()), Some("new"));
        assert_eq!(rx.try_recv().ok().as_deref(), Some(&b"{}"[..]));

        // Disconnected last subscriber clears `last_lamp_sig`.
        drop(rx);
        apply_lamp_broadcast(&mut last, &mut lamps, Some((sig("gone"), frame)));
        assert!(lamps.is_empty());
        assert!(last.is_none());

        // Empty subscriber list with `lamp_ev == None` clears any stale signature.
        last = Some(sig("stale"));
        apply_lamp_broadcast(&mut last, &mut lamps, None);
        assert!(last.is_none());
    }
}
