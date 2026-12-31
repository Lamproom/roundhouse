//! Command-line entry points.

use anyhow::{anyhow, Result};
use rh_core::config::Config;
use rh_core::model::{DiskKind, Level, Snapshot, UpdateGroup};
use rh_core::protocol::{Request, SubKind};
use rh_core::{human, paths};
use std::io::Write;
use std::time::Duration;

const HELP: &str = "\
rh: Roundhouse, a system drawer that opens from your bar

Usage:
  rh toggle [--tab NAME] [--host NAME] [--center]
                                      open or close the drawer from the clicked icon
  rh show [--tab NAME] [--host NAME] [--center]
                                      open the drawer
  rh hide                             close the drawer
  rh open [--view fleet|snapshots|storage] [--host NAME]
                                      open the full-screen Fleet Operations window
  rh bar                              the waybar module (prints JSON lines)
  rh session [on|off|toggle]          a recording session: audio dropouts and loud
                                      fans light the lamp (no argument: show it)
  rh ack [WHAT|all] [--for 7d]        stop a reason lighting the lamp until it
                                      clears or gets worse (no argument: list)
  rh unack WHAT|all                   light the lamp for it again
  rh status [--host NAME] [--json] [--show-ip]
                                      print what the drawer shows (the public
                                      IP stays hidden without --show-ip)
  rh fleet [--json]                   list this machine and connected fleet peers
  rh updates [check]                  what waits to be installed, and whether a
                                      reboot is due; check asks the repositories,
                                      the AUR and Arch news (run it from a timer)
  rh updates start [--after-job | --at HH:MM]
                                      open a terminal that updates this machine,
                                      now, after the running Switchyard job, or
                                      at a time of day
  rh updates run [--after-job | --at HH:MM]
                                      update in this terminal, watched: the lamp
                                      lights when it stops to ask you something
  rh updates log [--json]             how recent update runs ended
  rh preflight [--json]               check readiness before updating or rebooting
  rh smart check                      read each drive's own health report (as root,
                                      or with smart_sudo in the config)
  rh smart history [--host NAME] [--json]
                                      show daily SMART write/wear/temp history
  rh storage [scan|growth] [--json]   scan watched directories or show growth and writers
  rh snapshots [list|diff|pin|unpin|prune|create] ...
                                      inspect or manage Snapper snapshots and Limine boot entries
  rh clean [trash|packages|orphans] [--window]
                                      empty the trash, drop old packages, or remove
                                      orphan packages; asks first (no argument: list)
  rh history [--since 24h] [--json]   what the lamp said, and when
  rh doctor [--audio]                 check the setup (--audio: is it fit to record?)
  rh daemon                           run the daemon in the foreground
  rh restart                          restart the daemon and the drawer (after an
                                      upgrade they do it on their own)
  rh --version

Tabs: machine, storage, network, ports, updates.
Config: ~/.config/roundhouse/config.toml
";

pub(crate) fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

pub(crate) fn value(args: &[String], name: &str) -> Option<String> {
    let eq = format!("{name}=");
    args.iter().enumerate().find_map(|(i, a)| {
        if a == name {
            args.get(i + 1).cloned()
        } else {
            a.strip_prefix(&eq).map(String::from)
        }
    })
}

/// One command's lines from the help.
fn usage(cmd: &str) -> String {
    let mut out = String::from("Usage:\n");
    let mut on = false;
    for l in HELP.lines() {
        if let Some(rest) = l.strip_prefix("  rh ") {
            on = rest.split_whitespace().next() == Some(cmd);
        } else if !l.starts_with("   ") {
            on = false;
        }
        if on {
            out.push_str(l);
            out.push('\n');
        }
    }
    out
}

/// What a command takes, so a typo is an error instead of being ignored:
/// its flags, its options with a value, and how many plain words.
fn takes(cmd: &str) -> Option<(&'static [&'static str], &'static [&'static str], usize)> {
    Some(match cmd {
        "toggle" | "show" => (&["--center"], &["--tab", "--host"], 0),
        "open" | "window" => (&[], &["--view", "--host"], 0),
        "status" => (&["--json", "--show-ip"], &["--host"], 0),
        "fleet" => (&["--json"], &[], 0),
        "preflight" => (&["--json"], &[], 0),
        "history" => (&["--json"], &["--since"], 0),
        "doctor" => (&["--audio"], &[], 0),
        "session" | "unack" => (&[], &[], 1),
        "updates" => (&["--after-job", "--json"], &["--at"], 1),
        "ack" => (&[], &["--for"], 1),
        "smart" => (&["--json"], &["--host"], 1),
        "storage" => (&["--json"], &[], 1),
        "snapshots" => (&["--json"], &["--config"], 8),
        "clean" => (&["--window", "--pause"], &[], 1),
        "hide" | "bar" | "daemon" | "restart" => (&[], &[], 0),
        _ => return None,
    })
}

fn check_args(cmd: &str, rest: &[String]) -> Result<()> {
    let Some((flags, values, words)) = takes(cmd) else {
        return Ok(());
    };
    let mut plain = 0;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        let name = a.split('=').next().unwrap_or(a);
        if flags.contains(&a.as_str()) {
            continue;
        }
        if values.contains(&name) {
            let v = match a.split_once('=') {
                Some((_, v)) => Some(v),
                None => it.next().map(String::as_str),
            };
            if v.is_none_or(|v| v.is_empty() || v.starts_with("--")) {
                return Err(anyhow!("{name} needs a value (try `rh {cmd} --help`)"));
            }
            continue;
        }
        if !a.starts_with('-') && plain < words {
            plain += 1;
            continue;
        }
        return Err(anyhow!(
            "`rh {cmd}` does not take `{a}` (try `rh {cmd} --help`)"
        ));
    }
    if let Some(t) = value(rest, "--tab") {
        let tabs = rh_core::config::TABS;
        if !tabs.contains(&t.as_str()) {
            return Err(anyhow!("no tab `{t}` (one of {})", tabs.join(", ")));
        }
    }
    Ok(())
}

pub fn run(args: &[String]) -> Result<i32> {
    let rest = args.get(1..).unwrap_or(&[]);
    if let Some(cmd) = args.first().filter(|c| takes(c).is_some()) {
        if rest.iter().any(|a| a == "--help" || a == "-h") {
            print!("{}", usage(cmd));
            return Ok(0);
        }
        check_args(cmd, rest)?;
    }
    match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => {
            print!("{HELP}");
            Ok(0)
        }
        Some("-V" | "--version" | "version") => {
            println!("rh {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some("daemon") => daemon(),
        Some("restart") => restart(),
        Some("bar") => bar(),
        Some(cmd @ ("toggle" | "show")) => open(cmd == "toggle", rest),
        Some("open" | "window") => open_window(rest),
        Some("hide") => {
            #[cfg(unix)]
            if let Ok(mut c) = rh_core::protocol::Client::connect() {
                match c.request_within(&Request::Ping, Duration::from_secs(1)) {
                    Ok(p) if p.stale => {
                        match c.request_within(&Request::Quit, Duration::from_secs(2)) {
                            Ok(q) if q.ok => c.wait_closed(Duration::from_secs(2)),
                            Ok(_) => {
                                if let Ok(r) = c.request(&Request::Hide) {
                                    if let Some(e) = r.error {
                                        return Err(anyhow!(e));
                                    }
                                }
                            }
                            Err(_) => {
                                drop(c);
                                if let Ok(mut fresh) = rh_core::protocol::Client::connect() {
                                    if let Ok(r) = fresh.request(&Request::Hide) {
                                        if let Some(e) = r.error {
                                            return Err(anyhow!(e));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Ok(_) => {
                        if let Ok(r) = c.request(&Request::Hide) {
                            if let Some(e) = r.error {
                                return Err(anyhow!(e));
                            }
                        }
                    }
                    Err(_) => {
                        drop(c);
                        if let Ok(mut fresh) = rh_core::protocol::Client::connect() {
                            if let Ok(r) = fresh.request(&Request::Hide) {
                                if let Some(e) = r.error {
                                    return Err(anyhow!(e));
                                }
                            }
                        }
                    }
                }
            }
            #[cfg(not(unix))]
            if rh_core::transport::daemon_alive() {
                ensure_daemon()?;
                send(&Request::Hide)?;
            }
            Ok(0)
        }
        Some("status") => status(
            value(rest, "--host").as_deref(),
            flag(rest, "--json"),
            flag(rest, "--show-ip"),
        ),
        Some("fleet") => fleet(flag(rest, "--json")),
        Some("session") => session(rest.first().map(String::as_str)),
        Some(cmd @ ("ack" | "unack")) => ack(cmd == "ack", rest),
        Some("updates") => match rest.first().map(String::as_str) {
            None => updates(),
            Some("check") => crate::updates::check(),
            #[cfg(unix)]
            Some("start") => crate::run::start(rest),
            #[cfg(unix)]
            Some("run") => crate::run::run(rest),
            #[cfg(unix)]
            Some("log") => crate::run::log(flag(rest, "--json")),
            Some(x) => Err(anyhow!(
                "`rh updates` does not take `{x}` (try `check`, `start`, `run` or `log`)"
            )),
        },
        Some("preflight") => crate::preflight::run(flag(rest, "--json")),
        Some("smart") => match rest.first().map(String::as_str) {
            Some("check") => crate::smart::check(),
            Some("history") => {
                crate::smart::history(value(rest, "--host").as_deref(), flag(rest, "--json"))
            }
            _ => Err(anyhow!("try `rh smart check` or `rh smart history`")),
        },
        Some("storage") => crate::storage::run(rest),
        #[cfg(unix)]
        Some("snapshots") => crate::snapshots::run(rest),
        #[cfg(unix)]
        Some("clean") => crate::clean::clean(rest),
        Some("history") => history(
            value(rest, "--since").as_deref().unwrap_or("24h"),
            flag(rest, "--json"),
        ),
        Some("doctor") if flag(rest, "--audio") => doctor_audio(),
        Some("doctor") => doctor(),
        Some(other) => Err(anyhow!("unknown command `{other}` (try `rh --help`)")),
    }
}

#[cfg(unix)]
fn daemon() -> Result<i32> {
    crate::daemon::run()
}

#[cfg(not(unix))]
fn daemon() -> Result<i32> {
    Err(anyhow!("the daemon does not run on this platform yet; macOS and Windows support comes with the tray app"))
}

#[cfg(not(unix))]
fn send(req: &Request) -> Result<()> {
    let r = rh_core::protocol::request(req)?;
    match r.error {
        Some(e) => Err(anyhow!(e)),
        None => Ok(()),
    }
}

/// Asks the daemon to quit and waits until that daemon is gone (its end of
/// the socket closes). Another may already be starting: the bar module
/// starts one as soon as its stream ends. False when the daemon refused (a
/// daemon from before `quit` does not know it).
fn stop_daemon() -> bool {
    use std::io::{BufRead, BufReader};
    let Ok(mut s) =
        rh_core::transport::connect_to(&paths::socket_path(), Some(Duration::from_secs(2)))
    else {
        return true;
    };
    let line = serde_json::to_string(&Request::Quit).unwrap_or_default();
    if writeln!(s, "{line}").is_err() {
        return true;
    }
    let mut lines = BufReader::new(s).lines();
    let ok = match lines.next() {
        Some(Ok(reply)) => {
            serde_json::from_str::<rh_core::protocol::Reply>(&reply).is_ok_and(|r| r.ok)
        }
        _ => true,
    };
    // The daemon exits right after its reply; wait for the close.
    ok && lines.all(|l| l.is_ok())
}

fn restart() -> Result<i32> {
    if !stop_daemon() {
        return Err(anyhow!(
            "the running daemon did not quit; stop it with `pkill -f 'rh daemon'`"
        ));
    }
    start_daemon()?;
    println!("rh: daemon restarted; the drawer starts on the next click");
    Ok(0)
}

#[cfg(unix)]
fn ensure_daemon_client() -> Result<rh_core::protocol::Client> {
    if let Ok(mut c) = rh_core::protocol::Client::connect() {
        if let Ok(r) = c.request_within(&Request::Ping, Duration::from_secs(1)) {
            if !r.stale {
                return Ok(c);
            }
            match c.request_within(&Request::Quit, Duration::from_secs(2)) {
                Ok(q) if q.ok => {
                    c.wait_closed(Duration::from_secs(2));
                }
                Ok(_) => return Ok(c),
                Err(_) => {}
            }
        }
    }
    start_daemon()?;
    rh_core::protocol::Client::connect()
}

/// Starts the daemon in the background when it is not running, and waits
/// for its socket. A daemon whose binary an upgrade replaced is swapped for
/// the new one first, so the command does not reach old code.
fn ensure_daemon() -> Result<()> {
    #[cfg(unix)]
    {
        let _ = ensure_daemon_client()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        if rh_core::transport::daemon_alive() {
            let stale = rh_core::protocol::request_within(&Request::Ping, Duration::from_secs(1))
                .is_ok_and(|r| r.stale);
            if !stale || !stop_daemon() {
                return Ok(());
            }
        }
        start_daemon()
    }
}

/// Whether systemd starts the daemon: its unit is enabled or up. A run with a
/// runtime directory of its own (a dev build, a test) never touches the unit.
fn systemd_owns() -> bool {
    std::env::var_os("ROUNDHOUSE_RUNTIME_DIR").is_none_or(|d| d.is_empty())
        && bar_anchor::systemd::owns(UNIT)
}

const UNIT: &str = "roundhouse.service";

/// A daemon answers a ping. A bare connect is not enough: a daemon that is
/// exiting can still accept for a moment.
fn daemon_answers() -> bool {
    rh_core::protocol::request_within(&Request::Ping, Duration::from_millis(500)).is_ok()
}

/// Starts a daemon in the background and waits until one answers.
///
/// A new daemon gives up when another holds the lock. That one may be
/// starting (it answers soon), or it may be the one that just quit: its
/// socket closes a moment before the kernel releases its lock. So a daemon
/// that gave up while nobody answers is started again.
///
/// Where roundhouse.service is enabled, systemd starts it, so the daemon does
/// not live and die with whichever bar asked first.
fn start_daemon() -> Result<()> {
    if systemd_owns() {
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        while std::time::Instant::now() < deadline {
            // Asked again while nobody answers: a unit started before the old
            // daemon let go of the lock has given up.
            bar_anchor::systemd::start(UNIT);
            for _ in 0..10 {
                if daemon_answers() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        return Err(anyhow!(
            "{UNIT} did not start; see `journalctl --user -u {UNIT}`"
        ));
    }
    let exe = paths::exe().ok_or_else(|| anyhow!("cannot find the rh binary"))?;
    let log = paths::daemon_log();
    let spawn = || -> Result<()> {
        let out = paths::open_private_append(&log)?;
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("daemon")
            // Not the caller's directory: it may be on a share or a stick
            // that could then not be unmounted.
            .current_dir("/")
            .stdin(std::process::Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Double-fork inside a new session so the daemon is immediately
            // reparented to init and the caller can reap the intermediate
            // child synchronously without leaking zombies.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    match libc::fork() {
                        -1 => Err(std::io::Error::last_os_error()),
                        0 => Ok(()),
                        _ => libc::_exit(0),
                    }
                });
            }
            let mut child = cmd.spawn()?;
            let _ = child.wait();
        }
        #[cfg(not(unix))]
        {
            let mut child = cmd.spawn()?;
            std::thread::spawn(move || child.wait());
        }
        Ok(())
    };
    spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut last_try = std::time::Instant::now();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        if daemon_answers() {
            return Ok(());
        }
        if last_try.elapsed() >= Duration::from_millis(500) {
            let _ = spawn();
            last_try = std::time::Instant::now();
        }
    }
    Err(anyhow!("the daemon did not start; see {}", log.display()))
}

fn open_window(args: &[String]) -> Result<i32> {
    let view = value(args, "--view");
    if let Some(v) = view.as_deref() {
        if !["fleet", "snapshots", "storage"].contains(&v) {
            return Err(anyhow!("no view `{v}` (one of fleet, snapshots, storage)"));
        }
    }
    let host = value(args, "--host");
    let board = paths::board().ok_or_else(|| {
        anyhow!("cannot find rh-board: install it next to rh or on PATH, then run `rh doctor`")
    })?;
    #[cfg(unix)]
    {
        let _ = ensure_daemon();
    }
    let mut cmd = std::process::Command::new(board);
    cmd.arg("--window");
    if let Some(v) = view {
        cmd.arg("--view").arg(v);
    }
    if let Some(h) = host {
        cmd.arg("--host").arg(h);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    cmd.spawn()?;
    Ok(0)
}

fn open(toggle: bool, args: &[String]) -> Result<i32> {
    // A click while an update waits on you goes to its terminal.
    #[cfg(unix)]
    if toggle && value(args, "--tab").is_none() && value(args, "--host").is_none() {
        if let Some(r) = crate::run::live().filter(|r| r.state == rh_core::model::RunState::Waiting)
        {
            if crate::run::focus(&r) {
                return Ok(0);
            }
        }
    }
    // Ask the compositor first: the cursor is still on the icon. When a click
    // handoff is already present, use it directly without reading config.toml,
    // waybar's layout, or contacting the compositor.
    let center = flag(args, "--center");
    let anchor = if center {
        bar_anchor::anchor("", bar_anchor::BarHint::default(), true)
    } else if let Some(a) = bar_anchor::handoff::read_click(false) {
        Some(a)
    } else {
        let (cfg, _) = Config::load();
        let comp = bar_anchor::compositor();
        let hint = if matches!(comp, Some("Hyprland" | "roadbed")) {
            bar_anchor::BarHint::default()
        } else {
            rh_core::waybar::load_layout().unwrap_or_default().hint()
        };
        bar_anchor::anchor(&cfg.bar.namespace, hint, false)
    };
    let tab = value(args, "--tab");
    let host = value(args, "--host");
    let req = if toggle {
        Request::Toggle { anchor, tab, host }
    } else {
        Request::Show { anchor, tab, host }
    };
    #[cfg(unix)]
    {
        let mut c = ensure_daemon_client()?;
        let r = c.request(&req)?;
        if let Some(e) = r.error {
            return Err(anyhow!(e));
        }
    }
    #[cfg(not(unix))]
    {
        ensure_daemon()?;
        send(&req)?;
    }
    Ok(0)
}

/// Runs the new `rh bar` in this process (same pid, same stdout to waybar)
/// after an upgrade replaced the binary.
#[cfg(unix)]
fn reexec_bar() {
    use std::os::unix::process::CommandExt;
    if let Some(exe) = paths::exe() {
        let err = std::process::Command::new(exe).arg("bar").exec();
        eprintln!("rh: cannot restart the bar module: {err}");
    }
}

#[cfg(not(unix))]
fn reexec_bar() {}

#[cfg_attr(not(unix), allow(dead_code))]
enum BarRead {
    Closed,
    TimedOut(&'static str),
}

#[cfg(unix)]
fn bar_connect() -> Result<std::os::unix::net::UnixStream> {
    rh_core::protocol::subscribe_raw_stream(SubKind::Bar)
}

#[cfg(not(unix))]
fn bar_connect() -> Result<()> {
    rh_core::protocol::subscribe_raw(SubKind::Bar).map(|_| ())
}

#[cfg(unix)]
fn read_bar_stream(
    s: std::os::unix::net::UnixStream,
    out: &mut impl Write,
    last: &mut String,
) -> std::io::Result<BarRead> {
    use std::io::{BufRead, BufReader, ErrorKind};

    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(s);
    let mut buf = String::new();
    let mut first = true;
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => break,
            Ok(_) => {
                if first {
                    first = false;
                    let _ = reader
                        .get_ref()
                        .set_read_timeout(Some(Duration::from_secs(30)));
                }
                let line = buf.trim_end_matches(&['\r', '\n'][..]);
                if line != *last {
                    writeln!(out, "{line}")?;
                    out.flush()?;
                    *last = line.to_string();
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Ok(BarRead::TimedOut(if first {
                    "Roundhouse daemon did not answer in time"
                } else {
                    "Roundhouse sampler stalled - check `rh status`"
                }));
            }
            Err(_) => break,
        }
    }
    Ok(BarRead::Closed)
}

#[cfg(not(unix))]
fn read_bar_stream(_: (), _out: &mut impl Write, _last: &mut String) -> std::io::Result<BarRead> {
    Ok(BarRead::Closed)
}

fn bar() -> Result<i32> {
    let (cfg, _) = Config::load();
    let offline = serde_json::to_string(&crate::bar::offline(&cfg))?;
    let mut out = std::io::stdout().lock();
    let mut last = String::new();
    // Starts the daemon when it is missing (first run, a crash, an
    // upgrade), at most every 10 seconds.
    let mut started: Option<std::time::Instant> = None;
    loop {
        // An upgrade: the old daemon retired and ended the stream. Become the
        // new bar, which starts the new daemon.
        if paths::exe_replaced() {
            reexec_bar();
        }
        match bar_connect() {
            Ok(stream) => match read_bar_stream(stream, &mut out, &mut last)? {
                BarRead::TimedOut(why) => {
                    let stale = serde_json::to_string(&crate::bar::offline_with(&cfg, why))?;
                    if last != stale {
                        writeln!(out, "{stale}")?;
                        out.flush()?;
                        last = stale;
                    }
                    continue;
                }
                BarRead::Closed => {
                    if paths::exe_replaced() {
                        continue;
                    }
                }
            },
            Err(_) if started.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) => {
                started = Some(std::time::Instant::now());
                let _ = ensure_daemon();
                continue;
            }
            Err(_) => {}
        }
        if last != offline {
            writeln!(out, "{offline}")?;
            out.flush()?;
            last = offline.clone();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SnapSource {
    Live,
    StaleDaemon(String),
    LocalFallback,
}

/// A snapshot from the running daemon only (no local fallback).
fn live_snapshot(full: bool) -> (Option<Snapshot>, SnapSource) {
    let src = match rh_core::protocol::request(&Request::Snapshot { full, host: None }) {
        Ok(r) if r.ok => {
            if let Some(s) = r.snapshot {
                if s.now > 0.0 {
                    return (Some(*s), SnapSource::Live);
                }
            }
            SnapSource::StaleDaemon("daemon returned an empty snapshot".into())
        }
        Ok(r) => SnapSource::StaleDaemon(
            r.error
                .unwrap_or_else(|| "daemon did not return a fresh snapshot".into()),
        ),
        Err(_) => SnapSource::LocalFallback,
    };
    (None, src)
}

/// Snapshot helper shared with CLI submodules (`preflight`, `storage`).
pub(crate) fn snapshot_for_cmd(full: bool) -> (Snapshot, bool) {
    let (s, src) = snapshot(full);
    (s, src == SnapSource::Live)
}

/// A snapshot from the daemon, or a fresh local one when it is not running or stale.
fn snapshot(full: bool) -> (Snapshot, SnapSource) {
    let (live, src) = live_snapshot(full);
    if let Some(s) = live {
        return (s, src);
    }
    let (cfg, err) = Config::load();
    let mut c = rh_core::collect::Collector::new();
    let mut s = if full {
        c.sample(true, true, None, &cfg);
        std::thread::sleep(Duration::from_millis(400));
        c.sample(true, true, None, &cfg)
    } else {
        c.sample(false, false, None, &cfg);
        std::thread::sleep(Duration::from_millis(200));
        c.sample(false, false, None, &cfg)
    };
    s.lamp = rh_core::lamp::evaluate(&s, &cfg.lamp);
    s.config_error = err;
    (s, src)
}

fn history(since: &str, json: bool) -> Result<i32> {
    let span = rh_core::parse_span(since)
        .ok_or_else(|| anyhow!("--since takes a span like 30m, 24h or 7d"))?;
    let entries = rh_core::history::read(&rh_core::history::file(), rh_core::now() - span);
    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(0);
    }
    if entries.is_empty() {
        println!("{}", quiet_history(since, span));
        return Ok(0);
    }
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for e in entries {
        let mut parts: Vec<String> = e
            .reasons
            .iter()
            .map(|r| rh_core::printable(&r.text))
            .collect();
        for r in &e.acked {
            parts.push(format!("acked: {}", rh_core::printable(&r.text)));
        }
        let mut what = parts.join("; ");
        if e.session {
            what = if what.is_empty() {
                "recording session".into()
            } else {
                format!("{what} (recording session)")
            };
        }
        writeln!(
            out,
            "{}  {:<9} {what}",
            rh_core::clock(e.t),
            e.level.as_str()
        )?;
    }
    out.flush()?;
    Ok(0)
}

/// What an empty history means. Only changes are kept, so it is not "calm"
/// if the lamp was lit before and stayed so, or if no daemon was watching.
fn quiet_history(since: &str, span: f64) -> String {
    let now = rh_core::now();
    let ping = rh_core::protocol::request(&Request::Ping).ok();
    let up_for = ping.as_ref().and_then(|r| r.started).map(|t| now - t);
    let last = rh_core::history::last_entry(&rh_core::history::file());
    let said = match (&last, &ping) {
        (Some(e), Some(_)) if e.level != Level::Calm => format!(
            "the lamp has been {} since {}",
            e.level.as_str(),
            rh_core::clock(e.t)
        ),
        (_, Some(_)) => "the lamp stayed calm".into(),
        (_, None) => "and no daemon is running, so nothing is being recorded".into(),
    };
    let watched = match up_for {
        Some(up) if up < span => format!(
            " (this daemon has been watching for {})",
            rh_core::duration(up)
        ),
        _ => String::new(),
    };
    format!("no changes in the last {since}: {said}{watched}")
}

fn session_line(s: &Snapshot) -> String {
    match &s.session {
        Some(x) => {
            let how = if x.auto {
                "started by a recording app, "
            } else {
                ""
            };
            format!(
                "on for {} ({how}dropouts and loud fans light the lamp)",
                rh_core::duration(s.now - x.since)
            )
        }
        None => "off".into(),
    }
}

fn session(arg: Option<&str>) -> Result<i32> {
    let on = match arg {
        None => {
            let (s, src) = live_snapshot(false);
            match (s, src) {
                (Some(s), SnapSource::Live) => println!("{}", session_line(&s)),
                (_, SnapSource::StaleDaemon(why)) => {
                    println!("off (daemon stalled: {})", rh_core::printable(&why))
                }
                _ => println!("off (the daemon is not running)"),
            }
            return Ok(0);
        }
        Some("on" | "start") => Some(true),
        Some("off" | "stop" | "end") => Some(false),
        Some("toggle") => None,
        Some(other) => {
            return Err(anyhow!(
                "unknown session argument `{other}` (on, off or toggle)"
            ))
        }
    };
    #[cfg(unix)]
    let r = {
        let mut c = ensure_daemon_client()?;
        c.request(&Request::Session { on })?
    };
    #[cfg(not(unix))]
    let r = {
        ensure_daemon()?;
        rh_core::protocol::request(&Request::Session { on })?
    };
    if let Some(e) = r.error {
        return Err(anyhow!(e));
    }
    if let Some(s) = r.snapshot {
        println!("recording session {}", session_line(&s));
    }
    Ok(0)
}

/// The reason `what` means: its key, else the only one whose key or words
/// contain it.
fn find_reason<'a>(
    what: &str,
    of: &'a [rh_core::model::Reason],
) -> Result<&'a rh_core::model::Reason> {
    if let Some(r) = of.iter().find(|r| r.key == what) {
        return Ok(r);
    }
    let low = what.to_lowercase();
    let hits: Vec<_> = of
        .iter()
        .filter(|r| r.key.to_lowercase().contains(&low) || r.text.to_lowercase().contains(&low))
        .collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => Err(anyhow!("no reason matches `{what}` (`rh ack` lists them)")),
        many => Err(anyhow!(
            "`{}` matches {}; give one key",
            rh_core::printable(what),
            many.iter()
                .map(|r| rh_core::printable(&r.key))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn ack(on: bool, args: &[String]) -> Result<i32> {
    let secs = match value(args, "--for") {
        Some(v) => Some(
            rh_core::parse_span(&v)
                .ok_or_else(|| anyhow!("--for takes a span like 30m, 24h or 7d"))?,
        ),
        None => None,
    };
    // The plain word, skipping `--for` and its value.
    let what = args
        .iter()
        .enumerate()
        .find(|(i, a)| !a.starts_with('-') && (*i == 0 || args[i - 1] != "--for"))
        .map(|(_, a)| a.as_str());
    #[cfg(unix)]
    let mut client = ensure_daemon_client()?;
    #[cfg(not(unix))]
    ensure_daemon()?;
    #[cfg(unix)]
    let (s, src) = {
        let r = client.request_within(
            &Request::Snapshot {
                full: false,
                host: None,
            },
            Duration::from_secs(5),
        )?;
        match (r.ok, r.snapshot) {
            (true, Some(snap)) => (*snap, SnapSource::Live),
            _ => {
                return Err(anyhow!(
                    "{}",
                    r.error.unwrap_or_else(|| "could not read snapshot".into())
                ));
            }
        }
    };
    #[cfg(not(unix))]
    let (s, src) = {
        let (s, src) = live_snapshot(false);
        match (s, src) {
            (Some(s), SnapSource::Live) => (s, SnapSource::Live),
            (_, SnapSource::StaleDaemon(why)) => {
                return Err(anyhow!("daemon is stale: {}", rh_core::printable(&why)));
            }
            _ => return Err(anyhow!("the daemon is not running")),
        }
    };
    let _ = src;
    let lamp = s.lamp;
    let Some(what) = what else {
        if !on {
            return Err(anyhow!("unack what? (`rh ack` lists them)"));
        }
        if lamp.reasons.is_empty() && lamp.acked.is_empty() {
            println!("nothing is lit");
        }
        for (tag, list) in [("lit", &lamp.reasons), ("acked", &lamp.acked)] {
            for r in list {
                println!(
                    "{tag:<6} {:<9} {}  ({})",
                    r.level.as_str(),
                    rh_core::printable(&r.text),
                    rh_core::printable(&r.key)
                );
            }
        }
        return Ok(0);
    };
    let of = if on { &lamp.reasons } else { &lamp.acked };
    let picked: Vec<_> = if what == "all" {
        of.iter().collect()
    } else {
        vec![find_reason(what, of)?]
    };
    if picked.is_empty() {
        println!(
            "{}",
            if on {
                "nothing is lit"
            } else {
                "nothing is acknowledged"
            }
        );
    }
    for r in picked {
        let key = r.key.clone();
        let req = if on {
            Request::Ack { key, secs }
        } else {
            Request::Unack { key }
        };
        #[cfg(unix)]
        {
            let reply = client.request(&req)?;
            if let Some(e) = reply.error {
                return Err(anyhow!(e));
            }
        }
        #[cfg(not(unix))]
        send(&req)?;
        println!(
            "{}: {}",
            if on { "acknowledged" } else { "lit again" },
            rh_core::printable(&r.text)
        );
    }
    Ok(0)
}

fn status(host: Option<&str>, json: bool, show_ip: bool) -> Result<i32> {
    let p = |s: &str| rh_core::printable(s);
    let (s, src) = if let Some(h) = host {
        let req = Request::Snapshot {
            full: true,
            host: Some(h.to_string()),
        };
        #[cfg(unix)]
        let r = {
            let mut c = ensure_daemon_client()?;
            c.request_within(&req, Duration::from_secs(12))?
        };
        #[cfg(not(unix))]
        let r = {
            ensure_daemon()?;
            rh_core::protocol::request_within(&req, Duration::from_secs(12))?
        };
        if !r.ok {
            return Err(anyhow!(
                "{}",
                r.error.unwrap_or_else(|| format!("could not read {h}"))
            ));
        }
        let snap = r
            .snapshot
            .ok_or_else(|| anyhow!("{h} returned no snapshot"))?;
        (*snap, SnapSource::Live)
    } else {
        snapshot(true)
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&s)?);
        return Ok(0);
    }
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let m = &s.machine;
    writeln!(
        out,
        "{} · {} · {} {} · up {}",
        p(&s.host.name),
        p(&s.host.os),
        std::env::consts::OS,
        p(&s.host.kernel),
        rh_core::duration(s.host.uptime)
    )?;
    match &src {
        SnapSource::Live => {}
        SnapSource::StaleDaemon(why) => {
            writeln!(
                out,
                "{:<12}showing a local sample (daemon: {})",
                "note",
                p(why)
            )?;
        }
        SnapSource::LocalFallback => {
            writeln!(
                out,
                "{:<12}daemon is not running; showing a local sample",
                "note"
            )?;
        }
    }
    let lamp = match s.lamp.level {
        _ if s.lamp.blind => "unknown: nothing on this machine can be read".to_string(),
        Level::Calm => "calm".to_string(),
        l => format!(
            "{}: {}",
            l.as_str(),
            s.lamp
                .reasons
                .iter()
                .map(|r| p(&r.text))
                .collect::<Vec<_>>()
                .join("; ")
        ),
    };
    writeln!(out, "{:<12}{lamp}", "lamp")?;
    for r in &s.lamp.acked {
        writeln!(out, "{:<12}acknowledged: {}", "", p(&r.text))?;
    }
    if !s.lamp.unwatched.is_empty() {
        let uw: Vec<_> = s.lamp.unwatched.iter().map(|u| p(u)).collect();
        writeln!(out, "{:<12}not watched: {}", "", uw.join(", "))?;
    }
    if s.session.is_some() {
        writeln!(out, "{:<12}{}", "session", session_line(&s))?;
    }
    let cfg = Config::load().0;
    let t = s
        .limits
        .as_ref()
        .map(rh_core::model::LampLimits::to_lamp_config)
        .unwrap_or_else(|| cfg.lamp.clone());
    let mut cpu = format!("{}  {:.0}%", p(&m.cpu.model), m.cpu.usage);
    if let Some(temp) = m.cpu.temp {
        cpu.push_str(&format!("  {}", t.cpu_temp(m.cpu.temp_limit).show(temp)));
    }
    writeln!(out, "{:<12}{cpu}", "cpu")?;
    writeln!(
        out,
        "{:<12}{} / {} ({:.0}%)  swap {} / {}",
        "memory",
        human(m.memory.used()),
        human(m.memory.total),
        m.memory.used_pct(),
        human(m.memory.swap_used),
        human(m.memory.swap_total)
    )?;
    let psi = |p: Option<rh_core::model::Psi>| {
        p.map(|p| format!("{:.2}", p.some60))
            .unwrap_or_else(|| "-".into())
    };
    writeln!(
        out,
        "{:<12}cpu {}  memory {}  io {}  (some, avg60)",
        "pressure",
        psi(m.pressure.cpu),
        psi(m.pressure.memory),
        psi(m.pressure.io)
    )?;
    for g in &m.gpus {
        let mut line = p(&g.name);
        if let Some(u) = g.usage {
            line.push_str(&format!("  {u:.0}%"));
        }
        if let Some(temp) = g.temp {
            line.push_str(&format!("  {}", t.gpu_temp(g.temp_limit).show(temp)));
        }
        if let (Some(u), Some(t)) = (g.vram_used, g.vram_total) {
            line.push_str(&format!("  {} / {}", human(u), human(t)));
        }
        writeln!(out, "{:<12}{line}", "gpu")?;
    }
    let mut fans: Vec<String> = m
        .fans
        .iter()
        .map(|f| format!("{} {} RPM", p(&f.name), f.rpm))
        .collect();
    fans.extend(
        m.gpus
            .iter()
            .filter_map(|g| g.fan.map(|f| format!("{} {f:.0}%", p(&g.name)))),
    );
    if !fans.is_empty() {
        writeln!(out, "{:<12}{}", "fans", fans.join("  "))?;
    }
    let n = &m.network;
    let rate = |b: f64| rh_core::collect::net::rate_in(b, &cfg.network.units);
    let ifaces: Vec<_> = n.interfaces.iter().map(|i| p(i)).collect();
    let mut net = format!(
        "down {}  up {}  ({})",
        rate(n.down),
        rate(n.up),
        ifaces.join(", ")
    );
    // Hidden unless asked for, so a shared terminal does not give it away.
    match (&n.public_ip, &n.public_ipv6) {
        (None, None) => {}
        _ if !show_ip => net.push_str("  public IP hidden (--show-ip)"),
        (v4, v6) => {
            for ip in [v4, v6].into_iter().flatten() {
                net.push_str(&format!("  public {}", p(ip)));
            }
        }
    }
    match n.nat_keeps_port {
        Some(true) => net.push_str("  (NAT keeps ports)"),
        Some(false) => net.push_str("  (NAT changes ports per peer)"),
        None => {}
    }
    writeln!(out, "{:<12}{net}", "network")?;
    let reach = |r: &rh_core::model::Reach| match (r.ok, r.ms) {
        (true, Some(ms)) => format!("{} {ms:.1} ms", p(&r.target)),
        (true, None) => format!("{} (waiting)", p(&r.target)),
        (false, _) if !r.ever => format!("{} (does not answer ping)", p(&r.target)),
        (false, _) => format!("{} NOT ANSWERING", p(&r.target)),
    };
    let mut way = vec![match &n.route {
        Some(r) => format!("route {} ({})", p(&r.text()), r.families()),
        None if !n.probed => "route not probed yet".into(),
        None => "no default route".into(),
    }];
    if let Some(g) = &n.gateway {
        way.push(format!("router {}", reach(g)));
    }
    match &n.internet {
        Some(i) => way.push(format!("internet {}", reach(i))),
        None if !n.probed => {}
        None => way.push("internet check off (network.internet_check)".into()),
    }
    if let Some(d) = &n.dns {
        way.push(format!("dns {}", reach(d)));
    }
    writeln!(out, "{:<12}{}", "", way.join("  "))?;
    if let Some(t) = &n.tailscale {
        writeln!(
            out,
            "{:<12}Tailscale {}{}  {} of {} peers online",
            "",
            p(&t.state),
            t.ips
                .first()
                .map(|ip| format!(" {}", p(ip)))
                .unwrap_or_default(),
            t.peers_online,
            t.peers
        )?;
    }
    for t in &n.tunnels {
        writeln!(
            out,
            "{:<12}{} {}  {}",
            "",
            p(&t.name),
            p(&t.text()),
            match (t.up, t.idle()) {
                (false, _) => "down".to_string(),
                (true, true) => "up, idle".to_string(),
                (true, false) => format!("up  down {}  up {}", rate(t.down), rate(t.up_rate)),
            }
        )?;
    }
    for l in &n.links {
        let mut line = p(&l.name);
        if let Some(sp) = l.speed {
            line.push_str(&format!("  {}", rh_core::collect::net::speed(sp)));
        }
        if let Some(dbm) = l.signal_dbm {
            line.push_str(&format!("  {dbm:.0} dBm"));
        }
        if l.up {
            line.push_str(&format!("  down {}  up {}", rate(l.down), rate(l.up_rate)));
        } else {
            line.push_str("  down (no link)");
        }
        if l.errors_minute > 0 {
            line.push_str(&format!("  {} errors/min", l.errors_minute));
        }
        if l.flaps_minute > 0 {
            line.push_str(&format!("  {} link drops/min", l.flaps_minute));
        }
        writeln!(out, "{:<12}{line}", "")?;
    }
    let a = &s.audio;
    if let Some(g) = &a.graph {
        writeln!(
            out,
            "{:<12}PipeWire {} @ {} Hz ({:.1} ms) on {}  DSP {:.0}%  {} dropouts in the last minute",
            "audio",
            g.quantum,
            g.rate,
            g.latency_ms(),
            p(&g.driver),
            g.load,
            g.xruns_minute
        )?;
    }
    for st in &a.streams {
        let mut line = format!(
            "{} {}",
            p(&st.card),
            if st.capture { "recording" } else { "playing" }
        );
        if let Some(o) = &st.owner {
            line.push_str(&format!(" via {}", p(o)));
        }
        if let Some(r) = st.rate {
            line.push_str(&format!("  {r} Hz"));
        }
        if !st.format.is_empty() {
            line.push_str(&format!(" {}", p(&st.format)));
        }
        if let Some(l) = st.latency_ms {
            line.push_str(&format!("  {l:.1} ms"));
        }
        writeln!(
            out,
            "{:<12}{line}",
            if a.graph.is_some() { "" } else { "audio" }
        )?;
    }
    if !a.midi.is_empty() {
        let midi: Vec<_> = a.midi.iter().map(|m| p(m)).collect();
        writeln!(out, "{:<12}{}", "midi", midi.join(", "))?;
    }
    writeln!(out, "storage")?;
    for d in &s.disks {
        let mut head = match (&d.model, d.kind) {
            (_, DiskKind::OnDemand) => format!("{} (automount, not mounted)", p(&d.name)),
            (Some(model), _) => format!("{} ({})", p(model), p(&d.name)),
            (None, _) => p(&d.name),
        };
        if let Some(temp) = d.temp {
            head.push_str(&format!("  {}", t.drive_temp(d.temp_limit).show(temp)));
        }
        writeln!(out, "  {head}")?;
        if d.kind == DiskKind::OnDemand {
            continue;
        }
        for f in &d.filesystems {
            let extra = if f.mounts.len() > 1 {
                format!(" +{}", f.mounts.len() - 1)
            } else {
                String::new()
            };
            let stale = if f.stale {
                format!("  ({})", p(&f.stale_text()))
            } else if let Some(ms) = f.probe_ms {
                format!("  ({ms:.0} ms{})", if f.slow() { ", slow" } else { "" })
            } else {
                String::new()
            };
            let mount = p(&paths_tilde(&f.mounts[0]));
            if f.total == 0 {
                writeln!(
                    out,
                    "    {:<24}{}",
                    format!("{mount}{extra}"),
                    p(&f.stale_text())
                )?;
                continue;
            }
            writeln!(
                out,
                "    {:<24}{:>8} / {:<8}{:>4.0}%{stale}",
                format!("{mount}{extra}"),
                human(f.used),
                human(f.total),
                f.used_pct()
            )?;
        }
    }
    print_health(&mut out, &s)?;
    print_updates(&mut out, &s)?;
    for h in &s.remotes {
        let state = if h.auth_failed {
            "bad token".into()
        } else if h.unseen {
            "not seen: Switchyard is not answering".into()
        } else if h.blind {
            "blind (nothing readable)".into()
        } else if h.stale {
            "stale (clock or frozen sample)".into()
        } else if h.online {
            match h.reasons.first() {
                Some(r) => format!("{}: {}", h.level.as_str(), p(&r.text)),
                None => "calm".into(),
            }
        } else if h.ever && h.sleeps {
            "asleep or off".into()
        } else if h.ever || h.overdue {
            "not answering".into()
        } else {
            "never answered".into()
        };
        writeln!(
            out,
            "{:<12}{} ({})  {state}",
            "remote",
            p(&h.name),
            p(&h.addr)
        )?;
    }
    if !s.ports.is_empty() {
        writeln!(out, "ports")?;
        for p_entry in &s.ports {
            let who = match (&p_entry.process, &p_entry.cwd) {
                (Some(proc_), Some(cwd)) => format!("{} in {}", p(proc_), p(&paths_tilde(cwd))),
                (Some(proc_), None) => p(proc_),
                (None, _) if p_entry.uid == 0 => "system".into(),
                (None, _) => format!("uid {}", p_entry.uid),
            };
            let exp = match p_entry.exposure.as_str() {
                "all" => "EVERY INTERFACE".to_string(),
                "address" => p(&p_entry.addr),
                _ => "this machine".to_string(),
            };
            writeln!(
                out,
                "    {:<10}{:<18}{who}",
                format!(
                    ":{}{}",
                    p_entry.port,
                    if p_entry.proto == "udp" { "/udp" } else { "" }
                ),
                exp
            )?;
        }
    }
    if !s.net_apps.is_empty() {
        writeln!(out, "talking out")?;
        for a in s.net_apps.iter().filter(|a| !a.gone).take(8) {
            let traffic = if a.down + a.up > 0.0 {
                format!("↓ {} ↑ {}", rate(a.down), rate(a.up))
            } else {
                String::new()
            };
            writeln!(
                out,
                "    {:<24}{traffic:<24}{}  {}",
                p(&a.name),
                p(&a.counts()),
                p(&a.peers_text(2))
            )?;
        }
    }
    let busy: Vec<_> = s.cpu_apps.iter().filter(|a| !a.gone).take(3).collect();
    if !busy.is_empty() {
        writeln!(out, "cpu by app (cores of {})", m.cpu.threads.max(1))?;
        for a in busy {
            writeln!(
                out,
                "    {:<24}{:>8}  {}",
                p(&a.name),
                rh_core::model::cores_text(a.recent),
                p(&a.describe())
            )?;
        }
    }
    if !s.apps.is_empty() {
        writeln!(out, "apps")?;
        for a in s.apps.iter().take(6) {
            let cap = a
                .cap
                .map(|c| format!(" of {}", human(c)))
                .unwrap_or_default();
            writeln!(
                out,
                "    {:<24}{:>8}{cap}  {}",
                p(&a.name),
                human(a.mem),
                p(&a.detail)
            )?;
        }
    }
    if let Some(e) = &s.config_error {
        writeln!(out, "\nconfig: {}", p(e))?;
    }
    out.flush()?;
    Ok(0)
}

/// `rh updates`: the Updates tab as text.
fn updates() -> Result<i32> {
    let (s, _) = snapshot(true);
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if !s.updates.supported {
        writeln!(
            out,
            "This machine has no pacman, so there are no updates to show."
        )?;
        out.flush()?;
        return Ok(0);
    }
    print_updates(&mut out, &s)?;
    let p = rh_core::printable;
    for u in s
        .updates
        .pending
        .iter()
        .filter(|u| u.group != UpdateGroup::Rebuild)
    {
        writeln!(
            out,
            "    {:<28} {:<26} {}",
            p(&u.name),
            p(&u.change()),
            u.note()
        )?;
    }
    out.flush()?;
    Ok(0)
}

/// What crashed or was killed, what the drives say about themselves, and
/// what the trash, the caches and the snapshots hold.
fn print_health(out: &mut impl Write, s: &Snapshot) -> std::io::Result<()> {
    let p = rh_core::printable;
    let h = &s.machine.health;
    for d in &h.smart {
        writeln!(out, "    {:<24}{}", p(&d.name), p(&d.sentence()))?;
    }
    for r in &s.reclaim {
        writeln!(
            out,
            "    {:<24}{:>8}{}",
            p(&paths_tilde(&r.path)),
            human(r.bytes),
            if r.partial { " or more" } else { "" }
        )?;
    }
    if let Some(sn) = &s.snapshots {
        for c in &sn.configs {
            let count = c
                .count
                .map_or("count not readable".into(), |n| n.to_string());
            writeln!(
                out,
                "    {:<24}{count}",
                format!("snapshots of {}", p(&c.name))
            )?;
        }
    }
    let ago = |at: f64| rh_core::duration((s.now - at).max(0.0));
    for k in &h.oomd {
        writeln!(
            out,
            "{:<12}systemd-oomd killed {} {} ago",
            "memory",
            p(&k.unit),
            ago(k.at)
        )?;
    }
    for c in &h.crashes {
        let exe = match c.exe.as_str() {
            "" => c.name(),
            e => e,
        };
        writeln!(
            out,
            "{:<12}{} ({}) {} ago; `coredumpctl info {}`",
            "crash",
            p(&paths_tilde(exe)),
            c.signal_name(),
            ago(c.at),
            c.pid
        )?;
    }
    Ok(())
}

/// The updates part of `rh status`; nothing on a machine without pacman.
fn print_updates(out: &mut impl Write, s: &Snapshot) -> std::io::Result<()> {
    let (u, p) = (&s.updates, rh_core::printable);
    if !u.supported {
        return Ok(());
    }
    writeln!(out, "{:<12}{}", "updates", p(&u.sentence(s.job(), s.now)))?;
    for n in &u.news {
        writeln!(out, "    Arch news: {}  {}", p(&n.title), p(&n.link))?;
    }
    for m in &u.merge {
        writeln!(out, "    to merge: {}", p(m))?;
    }
    for e in &u.errors {
        writeln!(out, "    last check: {}", p(e))?;
    }
    for f in &u.firmware {
        writeln!(
            out,
            "    firmware: {}  {} -> {}  {}",
            p(&f.device),
            p(&f.old),
            p(&f.new),
            p(&f.urgency)
        )?;
    }
    if let Some(r) = &u.run {
        writeln!(out, "    update run: {}", p(&r.text(s.now)))?;
    }
    let sec = &u.security;
    if sec.at > 0.0 {
        let fixes: usize = sec.packages.iter().map(|f| f.fixes).sum();
        let behind = sec
            .packages
            .iter()
            .filter(|f| f.debian_behind.is_some())
            .count();
        let uncertain: usize = sec.packages.iter().map(|f| f.uncertain.len()).sum();
        let mut extras = vec![];
        if behind > 0 {
            extras.push(format!("Debian behind on {behind}"));
        }
        if !sec.unchecked.is_empty() {
            extras.push(format!("{} not checked", sec.unchecked.len()));
        }
        if uncertain > 0 {
            extras.push(format!("{uncertain} uncertain backport(s)"));
        }
        let extra = if extras.is_empty() {
            String::new()
        } else {
            format!(", {}", extras.join(", "))
        };
        writeln!(
            out,
            "    security fixes: {fixes} known, no data for {} updates{extra}",
            sec.unknown.len()
        )?;
        for f in &sec.packages {
            for e in &f.exploited {
                writeln!(
                    out,
                    "    EXPLOITED: {} fixes {} ({}), listed {}",
                    p(&f.name),
                    p(&e.cve),
                    p(&e.what),
                    p(&e.added)
                )?;
            }
            for e in &f.uncertain {
                writeln!(
                    out,
                    "    UNCERTAIN BACKPORT: {} {} ({}), listed {}",
                    p(&f.name),
                    p(&e.cve),
                    p(&e.what),
                    p(&e.added)
                )?;
            }
            if let Some(sid) = &f.debian_behind {
                writeln!(
                    out,
                    "    note: Debian is behind on {} (sid {})",
                    p(&f.name),
                    p(sid)
                )?;
            }
        }
        if !sec.unchecked.is_empty() {
            let names: Vec<_> = sec.unchecked.iter().map(|n| p(n)).collect();
            writeln!(
                out,
                "    not checked (last security check failed or stale): {}",
                names.join(", ")
            )?;
        }
    }
    Ok(())
}

fn paths_tilde(p: &str) -> String {
    static HOME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let h = HOME.get_or_init(|| paths::home().to_string_lossy().into_owned());
    match p.strip_prefix(h.as_str()) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => p.to_string(),
    }
}

fn check(ok: Option<bool>, what: &str, detail: &str) {
    let tag = match ok {
        Some(true) => "ok  ",
        Some(false) => "fail",
        None => "info",
    };
    let what = rh_core::printable(what);
    let detail = rh_core::printable(detail);
    if detail.is_empty() {
        println!("{tag} {what}");
    } else {
        println!("{tag} {what}: {detail}");
    }
}

fn sys(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

/// Is the machine set up to record without dropouts? Every line is a fact
/// and, where it matters, the fix.
fn doctor_audio() -> Result<i32> {
    use rh_core::collect::audio;
    let mut failed = false;

    // CPU frequency: a governor that ramps slowly costs small buffers.
    let cpu = "/sys/devices/system/cpu/cpu0/cpufreq";
    let governor = sys(&format!("{cpu}/scaling_governor"));
    let epp = sys(&format!("{cpu}/energy_performance_preference"));
    let driver = sys(&format!("{cpu}/scaling_driver")).unwrap_or_default();
    match (governor.as_deref(), epp.as_deref()) {
        (Some("performance"), _) | (_, Some("performance")) => check(
            Some(true),
            "CPU frequency",
            &format!("{driver}, {} (clocks stay up)", epp.as_deref().or(governor.as_deref()).unwrap_or("-")),
        ),
        (Some(g), e) => check(
            None,
            "CPU frequency",
            &format!(
                "{driver}, governor {g}{}: fine for playback; for buffers under 128 samples set the EPP (or governor) to performance while recording",
                e.map(|e| format!(", EPP {e}")).unwrap_or_default()
            ),
        ),
        (None, _) => check(None, "CPU frequency", "no cpufreq; nothing to tune"),
    }

    // PipeWire's data thread must run realtime, or anything busy delays it.
    match audio::pipewire_rt() {
        Some(Some((thread, prio))) => check(
            Some(true),
            "PipeWire realtime",
            &format!("{thread} runs realtime at priority {prio}"),
        ),
        Some(None) => {
            failed = true;
            check(
                Some(false),
                "PipeWire realtime",
                "no realtime thread; check that rtkit is running or give your user an rtprio limit (the realtime-privileges group on Arch)",
            )
        }
        None => check(None, "PipeWire realtime", "PipeWire is not running"),
    }

    // Apps that ask for realtime themselves (a DAW on JACK or ALSA).
    let limit = sys("/proc/self/limits").and_then(|l| audio::parse_rtprio_limit(&l));
    let rtkit = std::fs::read_dir("/proc").ok().is_some_and(|rd| {
        let mut buf = [0u8; 64];
        rd.flatten().any(|e| {
            let name = e.file_name();
            let Some(ns) = name.to_str() else {
                return false;
            };
            if ns.is_empty() || !ns.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            let Ok(mut f) = std::fs::File::open(format!("/proc/{ns}/comm")) else {
                return false;
            };
            use std::io::Read;
            let n = f.read(&mut buf).unwrap_or(0);
            std::str::from_utf8(&buf[..n]).is_ok_and(|s| s.trim() == "rtkit-daemon")
        })
    });
    match (limit, rtkit) {
        (Some(n), _) if n > 0 => check(Some(true), "realtime limit", &format!("apps may use priority {n}")),
        (_, true) => check(
            Some(true),
            "realtime limit",
            "0, but rtkit grants realtime to apps that ask (a DAW that wants more needs the realtime-privileges group)",
        ),
        _ => check(
            None,
            "realtime limit",
            "0 and no rtkit: apps cannot get realtime; install realtime-privileges and add yourself to its group",
        ),
    }

    // Kernel preemption and threaded interrupts.
    let version = sys("/proc/sys/kernel/version").unwrap_or_default();
    let cmdline = sys("/proc/cmdline").unwrap_or_default();
    let has = |w: &str| cmdline.split_whitespace().any(|x| x == w);
    if version.contains("PREEMPT_RT") {
        check(Some(true), "kernel", "realtime kernel (PREEMPT_RT)");
    } else if has("preempt=full") {
        check(Some(true), "kernel", "full preemption (preempt=full)");
    } else if version.contains("PREEMPT_DYNAMIC") {
        check(
            None,
            "kernel",
            "PREEMPT_DYNAMIC without preempt=full; add preempt=full to the kernel command line for lower latency",
        );
    } else {
        check(None, "kernel", "no preemption flags found");
    }
    if has("threadirqs") || version.contains("PREEMPT_RT") {
        check(Some(true), "threaded IRQs", "on");
    } else {
        check(
            None,
            "threaded IRQs",
            "off; add threadirqs to the kernel command line so the sound card's interrupt can be prioritized",
        );
    }

    // USB audio interfaces that may autosuspend drop out mid-take.
    let usb = audio::usb_power();
    if usb.is_empty() {
        check(None, "USB audio", "no USB sound cards");
    }
    for (name, control) in usb {
        if control == "on" {
            check(Some(true), &name, "USB autosuspend off");
        } else {
            check(
                None,
                &name,
                &format!("USB power/control is {control}: it may autosuspend; a udev rule setting it to on keeps it awake"),
            );
        }
    }
    Ok(if failed { 1 } else { 0 })
}

fn doctor() -> Result<i32> {
    let r = doctor_setup();
    check(
        None,
        "audio",
        "`rh doctor --audio` checks whether the machine is fit to record",
    );
    r
}

/// What the daemon itself has cost since it started: ", 0.15% of one core
/// over 2d 4h".
fn cost(ping: &rh_core::protocol::Reply) -> String {
    let (Some(pid), Some(started)) = (ping.pid, ping.started) else {
        return String::new();
    };
    let up = rh_core::now() - started;
    let used = sys(&format!("/proc/{pid}/stat")).and_then(|s| rh_core::collect::cpu_seconds(&s));
    match used {
        Some(used) if up > 1.0 => format!(
            ", {:.2}% of one core over {}",
            used / up * 100.0,
            rh_core::duration(up)
        ),
        _ => String::new(),
    }
}

/// Whether the drawer is installed, its libraries load, and it is this
/// version.
fn doctor_board() -> bool {
    let Some(p) = paths::board() else {
        check(
            Some(false),
            "drawer",
            "rh-board is neither next to rh nor on PATH, so clicking the lamp opens nothing",
        );
        return false;
    };
    let at = p.display();
    let out = std::process::Command::new(&p).arg("--version").output();
    match out {
        Ok(o) if o.status.success() => {
            let said = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let mine = concat!("rh-board ", env!("CARGO_PKG_VERSION"));
            let same = said == mine;
            check(
                Some(same),
                "drawer",
                &if same {
                    at.to_string()
                } else {
                    format!(
                        "{at} is {said:?}, rh is {}; install them together",
                        env!("CARGO_PKG_VERSION")
                    )
                },
            );
            same
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            check(
                Some(false),
                "drawer",
                &format!(
                    "{at} does not run ({}); it needs gtk4 and gtk4-layer-shell",
                    err.lines().next().unwrap_or("no message")
                ),
            );
            false
        }
        Err(e) => {
            check(Some(false), "drawer", &format!("{at} does not run ({e})"));
            false
        }
    }
}

/// Gantry is on screen. There is none on Windows.
fn gantry_running() -> bool {
    #[cfg(unix)]
    {
        bar_anchor::gantry::running()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Whether waybar's config runs `rh bar` somewhere it can be seen.
fn doctor_waybar() -> bool {
    let mut ok = true;
    match rh_core::waybar::config_path() {
        Some(p) => {
            let l = rh_core::waybar::load_layout().unwrap_or_default();
            check(
                Some(true),
                "waybar config",
                &format!(
                    "{} (position {})",
                    p.display(),
                    l.position.as_deref().unwrap_or("top")
                ),
            );
            if let Some(exec) = &l.exec {
                let bin = exec.split_whitespace().next().unwrap_or(exec);
                let path = paths::expand(bin);
                let found = if bin.contains('/') {
                    path.is_file()
                } else {
                    std::env::var_os("PATH")
                        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
                };
                ok &= found;
                check(
                    Some(found),
                    "waybar module",
                    &if found {
                        format!("runs `{exec}`")
                    } else {
                        format!("runs `{exec}`, and there is no {bin}")
                    },
                );
                if l.along.is_none() {
                    ok = false;
                    check(
                        Some(false),
                        "waybar module",
                        "it is defined but in none of modules-left, modules-center and modules-right",
                    );
                }
            } else {
                check(
                    None,
                    "waybar module",
                    "nothing in this config runs `rh bar`; see \"Put it in your bar\" in the README",
                );
            }
        }
        None => check(
            None,
            "bar",
            "neither Gantry nor a waybar config found; see \"Put it in your bar\" in the README",
        ),
    }
    ok
}

fn doctor_setup() -> Result<i32> {
    let mut failed = false;
    let (cfg, err) = Config::load();
    match err {
        Some(e) => {
            failed = true;
            check(Some(false), "config", &e);
        }
        None if paths::config_file().exists() => check(
            Some(true),
            "config",
            &paths::config_file().display().to_string(),
        ),
        None => check(None, "config", "no config file, using defaults"),
    }
    let ping = rh_core::protocol::request(&Request::Ping).ok();
    let daemon_fresh = ping
        .as_ref()
        .is_some_and(|r| r.sample_age.is_none_or(|age| age <= 30.0));
    if ping.is_some() && !daemon_fresh {
        failed = true;
    }
    check(
        ping.as_ref().map(|_| daemon_fresh),
        "daemon",
        &match &ping {
            Some(r) => match r.sample_age {
                Some(age) if age > 30.0 => format!(
                    "running, but last sample was {} ago (stalled)",
                    rh_core::duration(age)
                ),
                Some(age) => format!("running (last sample {:.1}s ago{})", age, cost(r)),
                None => format!("running{}", cost(r)),
            },
            None => "not running (`rh bar` or `rh toggle` starts it)".into(),
        },
    );
    match bar_anchor::compositor() {
        Some(wm @ ("Hyprland" | "roadbed")) => check(
            Some(true),
            "compositor",
            &format!("{wm}: the drawer opens from the clicked icon"),
        ),
        Some(wm) if gantry_running() => check(
            Some(true),
            "compositor",
            &format!("{wm}: the drawer opens from the icon you click in Gantry"),
        ),
        Some(wm) => check(
            Some(true),
            "compositor",
            &format!(
                "{wm}: the drawer opens on the clicked bar, where waybar's config puts the module"
            ),
        ),
        None => check(
            None,
            "compositor",
            "not Hyprland, roadbed, niri or sway; the drawer opens centered",
        ),
    }
    // Gantry finds `rh` by itself and needs no config, so with it on screen a
    // Waybar config left from before says nothing about this bar.
    if gantry_running() {
        check(
            Some(true),
            "bar",
            "Gantry is running, and shows Roundhouse without any config",
        );
    } else {
        failed |= !doctor_waybar();
    }
    failed |= !doctor_board();
    let (s, _) = snapshot(false);
    check(
        s.machine.cpu.temp.is_some().then_some(true),
        "CPU temperature",
        &s.machine
            .cpu
            .temp
            .map(|t| format!("{t:.0}°C"))
            .unwrap_or_else(|| "no sensor found".into()),
    );
    if s.machine.gpus.is_empty() {
        check(
            None,
            "GPUs",
            "none found (NVIDIA needs its driver's NVML library)",
        );
    } else {
        check(
            Some(true),
            "GPUs",
            &s.machine
                .gpus
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if s.machine.fans.is_empty() {
        check(
            None,
            "fans",
            "the board reports none; its sensor chip's driver may not be loaded (often nct6775 or it87: try `sudo modprobe nct6775`, then sensors-detect)",
        );
    } else {
        check(
            Some(true),
            "fans",
            &format!("{} spinning", s.machine.fans.len()),
        );
    }
    check(
        Some(!s.disks.is_empty()),
        "storage",
        &format!("{} disks and shares", s.disks.len()),
    );
    if std::path::Path::new("/var/lib/pacman/local").is_dir() {
        let at = std::fs::read_to_string(paths::updates_file())
            .ok()
            .and_then(|t| serde_json::from_str::<rh_core::updates::Checked>(&t).ok());
        let (ok, said) = match at {
            Some(c) if !c.errors.is_empty() => (Some(false), c.errors.join("; ")),
            Some(c) => {
                let age = rh_core::now() - c.at;
                (
                    (age < rh_core::updates::OLD_AFTER).then_some(true),
                    format!("checked {} ago", rh_core::duration(age)),
                )
            }
            None => (
                None,
                "never checked; run `rh updates check` once a day from a timer".into(),
            ),
        };
        check(ok, "updates", &said);
    }
    if let Some(l) = &cfg.remote.listen {
        match rh_core::remote::listen_addr(l) {
            Ok(a) if cfg.remote.token.is_empty() => {
                failed = true;
                check(
                    Some(false),
                    "remote",
                    &format!("listening on {a} but remote.token is empty, so nothing is served"),
                )
            }
            Ok(a) if ping.is_some() => {
                match rh_core::remote::ask_status(&a.to_string(), &cfg.remote.token) {
                    rh_core::remote::AskResult::Ok(_) | rh_core::remote::AskResult::Starting => {
                        check(Some(true), "remote", &format!("serving the lamp on {a}"))
                    }
                    rh_core::remote::AskResult::BadToken => {
                        failed = true;
                        check(
                            Some(false),
                            "remote",
                            &format!("listener on {a} rejected configured remote.token"),
                        )
                    }
                    rh_core::remote::AskResult::Unreachable => {
                        failed = true;
                        check(
                            Some(false),
                            "remote",
                            &format!("configured to listen on {a}, but nothing answers there"),
                        )
                    }
                }
            }
            Ok(a) => check(
                None,
                "remote",
                &format!("configured to serve the lamp on {a} (daemon not running)"),
            ),
            Err(e) => {
                failed = true;
                check(Some(false), "remote", &e)
            }
        }
    }
    if !cfg.remote.hosts.is_empty() {
        for (h, res) in cfg
            .remote
            .hosts
            .iter()
            .zip(rh_core::remote::ask_all_status(&cfg.remote.hosts))
        {
            let label = format!("remote {}", h.name);
            match res {
                rh_core::remote::AskResult::Ok(v) => check(
                    Some(true),
                    &label,
                    &format!(
                        "{} ({}) answered ({})",
                        h.addr,
                        v.host.name,
                        v.lamp.level.as_str()
                    ),
                ),
                rh_core::remote::AskResult::Starting => {
                    check(Some(true), &label, &format!("{} is starting", h.addr))
                }
                rh_core::remote::AskResult::BadToken => {
                    failed = true;
                    check(
                        Some(false),
                        &label,
                        &format!("{} rejected our token", h.addr),
                    )
                }
                rh_core::remote::AskResult::Unreachable if h.sleeps => {
                    check(None, &label, &format!("{} did not answer (sleeps)", h.addr))
                }
                rh_core::remote::AskResult::Unreachable => {
                    failed = true;
                    check(Some(false), &label, &format!("{} is unreachable", h.addr))
                }
            }
        }
    }
    if cfg.remote.switchyard {
        match crate::switchyard::socket_path(&cfg) {
            Some(p) if p.exists() => {
                let sy: Vec<_> = s
                    .remotes
                    .iter()
                    .filter(|h| h.source == "switchyard")
                    .collect();
                if sy.is_empty() {
                    check(
                        Some(true),
                        "switchyard",
                        &format!("socket at {} (no peers with health yet)", p.display()),
                    );
                } else {
                    let list = sy
                        .iter()
                        .map(|h| {
                            let lvl = if h.online {
                                h.level.as_str()
                            } else if h.unseen {
                                "not seen"
                            } else if h.sleeps {
                                "asleep or off"
                            } else if h.state == "up" {
                                "no Roundhouse"
                            } else {
                                "offline"
                            };
                            format!("{} ({lvl})", h.name)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let lost =
                        |h: &rh_core::model::RemoteHost| !h.online && !h.sleeps && h.state != "up";
                    let mut hint = String::new();
                    if sy.iter().any(|h| lost(h) && !h.ever) {
                        hint.push_str("; one that is often off goes in remote.switchyard_sleeps");
                    }
                    check(
                        (!sy.iter().any(|h| lost(h))).then_some(true),
                        "switchyard",
                        &format!("{list}{hint}"),
                    );
                }
            }
            Some(p) => check(
                None,
                "switchyard",
                &format!("socket not found at {}", p.display()),
            ),
            None => check(None, "switchyard", "no socket path resolved"),
        }
    }
    Ok(if failed { 1 } else { 0 })
}

fn fleet(json: bool) -> Result<i32> {
    let (s, _) = snapshot(false);
    if json {
        let out = serde_json::json!({
            "local": {
                "name": s.host.name,
                "level": s.lamp.level.as_str(),
                "reasons": s.lamp.reasons,
                "blind": s.lamp.blind,
            },
            "remotes": s.remotes,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(0);
    }
    let p = |s: &str| rh_core::printable(s);
    let local_state = if s.lamp.blind {
        "blind"
    } else {
        s.lamp.level.as_str()
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    writeln!(
        out,
        "{:<16} {:<11} {:<9} {:<9} {}",
        p(&s.host.name),
        "local",
        "up",
        local_state,
        s.lamp
            .reasons
            .first()
            .map(|r| p(&r.text))
            .unwrap_or_default()
    )?;
    for h in &s.remotes {
        let src = if h.source.is_empty() {
            "tcp"
        } else {
            h.source.as_str()
        };
        let state = if h.online {
            "up"
        } else if !h.state.is_empty() {
            h.state.as_str()
        } else {
            "down"
        };
        let lvl = if !h.online {
            "offline"
        } else if h.blind {
            "blind"
        } else if h.stale {
            "stale"
        } else {
            h.level.as_str()
        };
        let note = h
            .reasons
            .first()
            .map(|r| p(&r.text))
            .filter(|t| !t.is_empty())
            .or_else(|| (!h.detail.is_empty()).then(|| p(&h.detail)))
            .unwrap_or_default();
        let inspect = if h.inspectable { " [live]" } else { "" };
        writeln!(
            out,
            "{:<16} {:<11} {:<9} {:<9} {}{}",
            p(&h.name),
            src,
            state,
            lvl,
            note,
            inspect
        )?;
    }
    out.flush()?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn typos_in_arguments_are_errors() {
        assert!(check_args("status", &args("--json --show-ip")).is_ok());
        assert!(check_args("status", &args("--jsno")).is_err());
        assert!(check_args("status", &args("extra")).is_err());
        assert!(check_args("history", &args("--since 24h --json")).is_ok());
        assert!(check_args("history", &args("--since=24h")).is_ok());
        assert!(check_args("history", &args("--since")).is_err());
        assert!(check_args("history", &args("--since --json")).is_err());
        assert!(check_args("toggle", &args("--tab storage --host rime --center")).is_ok());
        assert!(check_args("status", &args("--host rime --json")).is_ok());
        assert!(check_args("fleet", &args("--json")).is_ok());
        assert!(check_args("toggle", &args("--tab bogus")).is_err());
        assert!(check_args("session", &args("on")).is_ok());
        assert!(check_args("session", &args("on off")).is_err());
    }

    /// Every command in the help has a usage text of its own and a list of
    /// what it takes.
    #[test]
    fn every_command_has_help() {
        for l in HELP.lines().filter_map(|l| l.strip_prefix("  rh ")) {
            let cmd = l.split_whitespace().next().unwrap();
            if cmd.starts_with('-') {
                continue;
            }
            assert!(takes(cmd).is_some(), "{cmd}");
            assert!(usage(cmd).contains(&format!("rh {cmd}")), "{cmd}");
        }
        assert!(usage("session").contains("fans light the lamp"));
        assert!(!usage("status").contains("rh history"));
    }
}
