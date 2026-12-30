//! Drives a real `rh daemon` in a throwaway directory over its socket: the
//! bar and drawer subscriptions, toggle and hide, the show held for a drawer
//! that is still starting, recording sessions, a clean stop, and retiring
//! when an upgrade replaces the binary.

#![cfg(target_os = "linux")]

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Daemon {
    root: PathBuf,
    /// The `rh` this daemon runs.
    bin: PathBuf,
    child: Child,
}

/// `rh` pointed at a throwaway directory.
fn rh(root: &Path) -> Command {
    rh_at(Path::new(env!("CARGO_BIN_EXE_rh")), root)
}

fn rh_at(bin: &Path, root: &Path) -> Command {
    let mut c = Command::new(bin);
    c.env("ROUNDHOUSE_RUNTIME_DIR", root.join("run"))
        .env("ROUNDHOUSE_STATE_DIR", root.join("state"))
        .env("ROUNDHOUSE_CONFIG_DIR", root.join("config"))
        .env("XDG_RUNTIME_DIR", root.join("xdg"))
        // Never start a real drawer.
        .env("ROUNDHOUSE_BOARD", "/bin/true")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    c
}

impl Daemon {
    fn start(name: &str) -> Daemon {
        Daemon::with_config(name, "")
    }

    fn with_config(name: &str, config: &str) -> Daemon {
        Daemon::launch(name, config, false)
    }

    /// A daemon running its own copy of `rh`, which a test may replace the
    /// way an upgrade does.
    fn installed(name: &str) -> Daemon {
        Daemon::launch(name, "", true)
    }

    fn launch(name: &str, config: &str, copy: bool) -> Daemon {
        let root = std::env::temp_dir().join(format!("rh-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["run", "state", "config", "bin", "xdg"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("config/config.toml"), config).unwrap();
        let bin = if copy {
            install(&root.join("bin/rh"));
            root.join("bin/rh")
        } else {
            PathBuf::from(env!("CARGO_BIN_EXE_rh"))
        };
        let child = spawn(rh_at(&bin, &root).arg("daemon"));
        let d = Daemon { root, bin, child };
        d.wait();
        d
    }

    /// Waits until it listens.
    fn wait(&self) {
        let start = Instant::now();
        while !self.sock().exists() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "daemon never listened"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn sock(&self) -> PathBuf {
        self.root.join("run/rh.sock")
    }

    fn connect(&self) -> UnixStream {
        let s = UnixStream::connect(self.sock()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s
    }

    fn request(&self, line: &str) -> Value {
        let mut s = self.connect();
        writeln!(s, "{line}").unwrap();
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap()
    }

    fn subscribe(&self, kind: &str) -> impl Iterator<Item = Value> {
        let mut s = self.connect();
        writeln!(s, r#"{{"cmd":"subscribe","kind":"{kind}"}}"#).unwrap();
        BufReader::new(s)
            .lines()
            .map_while(Result::ok)
            .map(|l| serde_json::from_str(&l).unwrap())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Puts a fresh copy of the built `rh` at `to` the way `install` does: a new
/// file renamed over the old one, so a process running the old one sees its
/// binary as replaced.
fn install(to: &Path) {
    let tmp = to.with_extension("new");
    std::fs::copy(env!("CARGO_BIN_EXE_rh"), &tmp).unwrap();
    std::fs::rename(&tmp, to).unwrap();
}

/// Spawns, retrying while another test thread's fork still holds the
/// freshly copied binary open for writing (ETXTBSY).
fn spawn(cmd: &mut Command) -> Child {
    let start = Instant::now();
    loop {
        match cmd.spawn() {
            Ok(c) => return c,
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                assert!(start.elapsed() < Duration::from_secs(5), "{e}");
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("cannot start rh: {e}"),
        }
    }
}

/// Waits for a child to exit, for at most `limit`.
fn exit_within(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Some(s) = child.try_wait().unwrap() {
            return Some(s);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn event(v: &Value) -> &str {
    v["event"].as_str().unwrap_or("")
}

/// The next event that is not a snapshot.
fn next_action(events: &mut impl Iterator<Item = Value>) -> Value {
    events.find(|e| event(e) != "snapshot").unwrap()
}

#[test]
fn answers_and_feeds_the_bar() {
    let d = Daemon::start("bar");
    let ping = d.request(r#"{"cmd":"ping"}"#);
    assert_eq!(ping["ok"], true);
    assert_eq!(ping["version"], env!("CARGO_PKG_VERSION"));
    let bad = d.request("{\"cmd\":\"fly\"}");
    assert_eq!(bad["ok"], false);
    // The bar gets a formatted waybar line with the lamp as its class.
    let line = d.subscribe("bar").next().unwrap();
    assert!(["calm", "heads-up", "act"].contains(&line["class"].as_str().unwrap()));
    assert!(line["tooltip"].as_str().unwrap().contains("Memory"));
}

/// A reason that is known stops lighting the lamp, survives a restart, and
/// comes back when asked.
#[test]
fn an_acknowledged_reason_stays_quiet() {
    let mut d = Daemon::with_config("ack", "[lamp]\nmem_free_act = 100\n");
    let lamp = |d: &Daemon| d.request(r#"{"cmd":"snapshot"}"#)["snapshot"]["lamp"].clone();
    let has = |l: &Value, list: &str| {
        let l = l[list].as_array().cloned().unwrap_or_default();
        l.iter().any(|r| r["key"] == "mem.free")
    };
    let until = |d: &Daemon, list: &str| {
        let start = Instant::now();
        while !has(&lamp(d), list) {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", lamp(d));
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    until(&d, "reasons");
    let r = d.request(r#"{"cmd":"ack","key":"mem.free"}"#);
    let l = &r["snapshot"]["lamp"];
    assert!(has(l, "acked") && !has(l, "reasons"), "{r}");
    assert_eq!(d.request(r#"{"cmd":"ack","key":"no.such"}"#)["ok"], false);
    // A fresh daemon on the same state keeps it.
    d.request(r#"{"cmd":"quit"}"#);
    exit_within(&mut d.child, Duration::from_secs(5)).expect("daemon kept running");
    let _ = std::fs::remove_file(d.sock());
    d.child = spawn(rh(&d.root).arg("daemon"));
    d.wait();
    until(&d, "acked");
    assert!(!has(&lamp(&d), "reasons"));
    let r = d.request(r#"{"cmd":"unack","key":"mem.free"}"#);
    assert!(has(&r["snapshot"]["lamp"], "reasons"), "{r}");
    assert!(!d.root.join("state/acks.json").exists());
}

/// The chart's hour and day: the daemon keeps a point a minute and keeps
/// them across a restart.
#[test]
fn the_trend_survives_a_restart() {
    let mut d = Daemon::start("trend");
    let memory = |d: &Daemon| {
        let r = d.request(r#"{"cmd":"trend","span":3600}"#);
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["trend"]["span"], 3600.0);
        r["trend"]["series"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .find(|s| s["name"] == "memory")
            .map_or(0, |s| s["points"].as_array().map_or(0, Vec::len))
    };
    let start = Instant::now();
    while memory(&d) == 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "no trend");
        std::thread::sleep(Duration::from_millis(100));
    }
    d.request(r#"{"cmd":"quit"}"#);
    exit_within(&mut d.child, Duration::from_secs(5)).expect("daemon kept running");
    assert!(d.root.join("state/trend.json").exists());
    let _ = std::fs::remove_file(d.sock());
    d.child = spawn(rh(&d.root).arg("daemon"));
    d.wait();
    assert!(memory(&d) > 0, "the minute before the restart is gone");
}

/// `rh status` with the drawer closed prints what the drawer would show.
#[test]
fn a_full_snapshot_has_what_an_open_drawer_gets() {
    let d = Daemon::start("full");
    let s = d.request(r#"{"cmd":"snapshot","full":true}"#);
    let apps = |s: &Value| s["snapshot"]["apps"].as_array().map_or(0, Vec::len);
    assert!(apps(&s) > 0, "{s}");
    // The next tick goes back to the lamp's inputs.
    let start = Instant::now();
    while apps(&d.request(r#"{"cmd":"snapshot"}"#)) > 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "stayed deep");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn toggles_reach_the_drawer() {
    let d = Daemon::start("board");
    let mut board = d.subscribe("board");
    assert_eq!(event(&board.next().unwrap()), "snapshot");
    d.request(r#"{"cmd":"toggle","tab":"storage"}"#);
    let e = next_action(&mut board);
    assert_eq!((event(&e), e["tab"].as_str()), ("toggle", Some("storage")));
    d.request(r#"{"cmd":"hide"}"#);
    assert_eq!(event(&next_action(&mut board)), "hide");
}

/// A drawer that dies while open does not leave the daemon sampling for it.
#[test]
fn a_drawer_that_dies_is_not_visible() {
    let d = Daemon::start("crash");
    let mut s = d.connect();
    writeln!(s, r#"{{"cmd":"subscribe","kind":"board"}}"#).unwrap();
    let mut lines = BufReader::new(s.try_clone().unwrap()).lines();
    lines.next().unwrap().unwrap();
    d.request(r#"{"cmd":"board_visible","visible":true}"#);
    let apps = |d: &Daemon| {
        let s = d.request(r#"{"cmd":"snapshot"}"#);
        s["snapshot"]["apps"].as_array().map_or(0, Vec::len)
    };
    let until = |want: bool| {
        let start = Instant::now();
        while (apps(&d) > 0) != want {
            assert!(start.elapsed() < Duration::from_secs(10), "want {want}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    until(true);
    s.shutdown(std::net::Shutdown::Both).unwrap();
    drop((s, lines));
    until(false);
}

#[test]
fn a_starting_drawer_gets_the_show_it_missed() {
    let d = Daemon::start("pending");
    // No drawer yet: the daemon starts one (here /bin/true) and holds the
    // toggle as a show until a drawer subscribes.
    d.request(r#"{"cmd":"toggle","tab":"network"}"#);
    let mut board = d.subscribe("board");
    assert_eq!(event(&board.next().unwrap()), "snapshot");
    let e = board.next().unwrap();
    assert_eq!((event(&e), e["tab"].as_str()), ("show", Some("network")));
}

/// A click on a drawer that cannot start says why instead of doing nothing.
#[test]
fn a_drawer_that_gives_up_is_reported() {
    let root = std::env::temp_dir().join(format!("rh-e2e-noboard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for d in ["run", "state", "config", "xdg"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_rh"));
    let child = spawn(
        rh(&root)
            .env("ROUNDHOUSE_BOARD", "/bin/false")
            .arg("daemon"),
    );
    let d = Daemon { root, bin, child };
    d.wait();
    let r = d.request(r#"{"cmd":"toggle"}"#);
    assert_eq!(r["ok"], false, "{r}");
    let why = r["error"].as_str().unwrap();
    assert!(why.contains("board.log"), "{why}");
    // It is tried again on the next click, not held off.
    assert_eq!(d.request(r#"{"cmd":"show"}"#)["ok"], false);
}

#[test]
fn sessions_are_kept_and_recorded() {
    let d = Daemon::start("session");
    let r = d.request(r#"{"cmd":"session","on":true}"#);
    assert!(r["snapshot"]["session"]["since"].as_f64().unwrap() > 0.0);
    assert_eq!(r["snapshot"]["session"]["auto"], false);
    assert!(d.root.join("state/session.json").exists());
    // The sampler wakes for the change, so the next snapshot carries it and
    // the history records it.
    let start = Instant::now();
    loop {
        let s = d.request(r#"{"cmd":"snapshot"}"#);
        if s["snapshot"]["session"].is_object() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(100));
    }
    let history = std::fs::read_to_string(d.root.join("state/history.jsonl")).unwrap();
    assert!(history.contains(r#""session":true"#));
    let r = d.request(r#"{"cmd":"session","on":false}"#);
    assert!(r["snapshot"]["session"].is_null());
    assert!(!d.root.join("state/session.json").exists());
}

#[test]
fn stopping_removes_the_socket() {
    let mut d = Daemon::start("stop");
    let pid = d.child.id() as i32;
    // SAFETY: plain kill(2) on our own child.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let _ = d.child.wait();
    assert!(!Path::new(&d.sock()).exists());
}

#[cfg(debug_assertions)]
#[test]
fn a_panicking_sampler_takes_the_daemon_with_it() {
    let root = std::env::temp_dir().join(format!("rh-e2e-panic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for d in ["run", "xdg"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let mut child = spawn(rh(&root).env("ROUNDHOUSE_TEST_PANIC", "1").arg("daemon"));
    let status = exit_within(&mut child, Duration::from_secs(10));
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(status.expect("a frozen daemon").code(), Some(101));
}

#[test]
fn quit_tells_the_drawer_and_exits() {
    let mut d = Daemon::start("quit");
    let ping = d.request(r#"{"cmd":"ping"}"#);
    assert!(ping.get("stale").is_none(), "a fresh daemon is not stale");
    let mut board = d.subscribe("board");
    assert_eq!(event(&board.next().unwrap()), "snapshot");
    assert_eq!(d.request(r#"{"cmd":"quit"}"#)["ok"], true);
    assert_eq!(event(&next_action(&mut board)), "quit");
    let status = exit_within(&mut d.child, Duration::from_secs(5)).expect("daemon kept running");
    assert!(status.success());
    assert!(!d.sock().exists());
}

#[test]
fn an_upgraded_daemon_retires_within_a_tick() {
    let mut d = Daemon::installed("upgrade");
    let mut board = d.subscribe("board");
    assert_eq!(event(&board.next().unwrap()), "snapshot");
    install(&d.bin);
    // Until it retires, a ping says it runs old code.
    let start = Instant::now();
    let status = loop {
        if let Some(s) = d.child.try_wait().unwrap() {
            break s;
        }
        if let Ok(mut s) = UnixStream::connect(d.sock()) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = writeln!(s, r#"{{"cmd":"ping"}}"#);
            let mut out = String::new();
            if BufReader::new(s).read_line(&mut out).is_ok_and(|n| n > 0) {
                let r: Value = serde_json::from_str(&out).unwrap();
                assert_eq!(r["stale"], true, "{out}");
            }
        }
        // The sampler ticks every 5 seconds while the drawer is closed.
        assert!(start.elapsed() < Duration::from_secs(10), "never retired");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(status.success());
    assert_eq!(event(&next_action(&mut board)), "quit");
}

/// The bar module follows an upgrade on its own: the old daemon retires,
/// the bar re-executes itself in the same process, and the new bar starts
/// the new daemon.
#[test]
fn the_bar_brings_up_the_new_daemon_after_an_upgrade() {
    let mut d = Daemon::installed("bar-upgrade");
    let mut bar = spawn(rh_at(&d.bin, &d.root).arg("bar"));
    let exe = |pid: u32| std::fs::read_link(format!("/proc/{pid}/exe")).unwrap();
    // Give the bar a moment to subscribe. It re-executes either way: it
    // checks its binary before every connect too.
    std::thread::sleep(Duration::from_millis(500));
    install(&d.bin);
    let status = exit_within(&mut d.child, Duration::from_secs(10)).expect("daemon kept running");
    assert!(status.success());
    let start = Instant::now();
    let fresh = loop {
        if let Ok(mut s) = UnixStream::connect(d.sock()) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = writeln!(s, r#"{{"cmd":"ping"}}"#);
            let mut out = String::new();
            if BufReader::new(s).read_line(&mut out).is_ok_and(|n| n > 0) {
                break serde_json::from_str::<Value>(&out).unwrap();
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the bar never started a new daemon"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    // Stop the new daemon (it runs in its own session) before asserting.
    let _ = d.request(r#"{"cmd":"quit"}"#);
    let bar_exe = exe(bar.id());
    let _ = bar.kill();
    let _ = bar.wait();
    assert_eq!(fresh["ok"], true);
    assert!(
        fresh.get("stale").is_none(),
        "the new daemon is stale: {fresh}"
    );
    assert!(
        !bar_exe.to_string_lossy().ends_with("(deleted)"),
        "the bar still runs the old binary: {}",
        bar_exe.display()
    );
}

#[test]
fn a_second_daemon_leaves_the_first_alone() {
    let d = Daemon::start("twice");
    let status = rh(&d.root).arg("daemon").status().unwrap();
    // 75 (EX_TEMPFAIL), which the systemd unit does not restart.
    assert_eq!(status.code(), Some(75));
    assert!(d.sock().exists());
    assert_eq!(d.request(r#"{"cmd":"ping"}"#)["ok"], true);
}

#[test]
fn one_machine_reads_anothers_lamp() {
    // A free loopback port for the serving daemon.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let _server = Daemon::with_config(
        "remote-a",
        &format!("[remote]\nlisten = \"127.0.0.1:{port}\"\ntoken = \"s3cret\"\n"),
    );
    let watcher = Daemon::with_config(
        "remote-b",
        &format!(
            "[[remote.hosts]]\nname = \"a\"\naddr = \"127.0.0.1:{port}\"\ntoken = \"s3cret\"\n\n[[remote.hosts]]\nname = \"wrong\"\naddr = \"127.0.0.1:{port}\"\ntoken = \"guess\"\n"
        ),
    );
    let start = Instant::now();
    loop {
        let s = watcher.request(r#"{"cmd":"snapshot"}"#);
        let hosts = s["snapshot"]["remotes"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let a = hosts.iter().find(|h| h["name"] == "a");
        if a.is_some_and(|h| h["online"] == true) {
            let wrong = hosts.iter().find(|h| h["name"] == "wrong").unwrap();
            assert_eq!(wrong["online"], false, "a bad token must not be served");
            assert_eq!(
                wrong["auth_failed"], true,
                "a bad token must report auth_failed: {wrong}"
            );
            assert!(!a.unwrap()["hostname"].as_str().unwrap().is_empty());
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "never read the lamp: {s}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn ack_save_failure_leaves_lamp_lit() {
    let d = Daemon::with_config("ack-fail", "[lamp]\nmem_free_act = 100\n");
    let has = |l: &Value, list: &str| {
        l[list]
            .as_array()
            .into_iter()
            .flatten()
            .any(|r| r["key"] == "mem.free")
    };
    let start = Instant::now();
    loop {
        let s = d.request(r#"{"cmd":"snapshot"}"#);
        if has(&s["snapshot"]["lamp"], "reasons") {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{s}");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Block acks.json writes by replacing it with a directory.
    std::fs::create_dir_all(d.root.join("state/acks.json")).unwrap();
    let r = d.request(r#"{"cmd":"ack","key":"mem.free"}"#);
    assert_eq!(r["ok"], false, "{r}");
    let err = r["error"].as_str().unwrap_or("");
    assert!(err.contains("save"), "{err}");
    let after = d.request(r#"{"cmd":"snapshot"}"#);
    assert!(has(&after["snapshot"]["lamp"], "reasons"), "{after}");
    assert!(!has(&after["snapshot"]["lamp"], "acked"), "{after}");
}

#[test]
fn runtime_and_state_paths_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let d = Daemon::with_config("perms", "[lamp]\nmem_free_act = 100\n");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&d.root.join("run")), 0o700);
    assert_eq!(mode(&d.root.join("run/daemon.lock")), 0o600);

    let start = Instant::now();
    loop {
        let s = d.request(r#"{"cmd":"snapshot"}"#);
        let has = s["snapshot"]["lamp"]["reasons"]
            .as_array()
            .is_some_and(|a| a.iter().any(|r| r["key"] == "mem.free"));
        if has {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{s}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(d.request(r#"{"cmd":"session","on":true}"#)["ok"], true);
    assert_eq!(d.request(r#"{"cmd":"ack","key":"mem.free"}"#)["ok"], true);

    assert_eq!(mode(&d.root.join("state")), 0o700);
    assert_eq!(mode(&d.root.join("state/session.json")), 0o600);
    assert_eq!(mode(&d.root.join("state/acks.json")), 0o600);
    let hist = d.root.join("state/history.jsonl");
    let wait = Instant::now();
    while !hist.exists() {
        assert!(
            wait.elapsed() < Duration::from_secs(10),
            "history.jsonl not written"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(mode(&hist), 0o600);
}

#[test]
fn lamp_subscription_emits_on_connect_and_changes() {
    let d = Daemon::with_config("lamp-sub", "[lamp]\nmem_free_act = 100\nunits = false\n");
    // Wait for the first sample so subscribe sends immediately.
    let start = Instant::now();
    while d.request(r#"{"cmd":"snapshot"}"#)["ok"] != true {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
    }
    let has = |l: &Value, list: &str| {
        l[list]
            .as_array()
            .into_iter()
            .flatten()
            .any(|r| r["key"] == "mem.free")
    };
    let mut s = d.connect();
    writeln!(s, r#"{{"cmd":"subscribe","kind":"lamp"}}"#).unwrap();
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let first: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(first["event"], "lamp", "{first}");
    assert_eq!(first["view"]["lamp"]["level"], "act", "{first}");
    assert!(has(&first["view"]["lamp"], "reasons"), "{first}");

    // Acking changes the semantic lamp and pushes a fresh Event::Lamp.
    assert_eq!(d.request(r#"{"cmd":"ack","key":"mem.free"}"#)["ok"], true);
    line.clear();
    reader.read_line(&mut line).unwrap();
    let next: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(next["event"], "lamp", "{next}");
    assert!(has(&next["view"]["lamp"], "acked"), "{next}");
    assert!(!has(&next["view"]["lamp"], "reasons"), "{next}");
}

#[test]
fn remote_board_streams_live_without_desktop_events_and_cleans_up() {
    let d = Daemon::start("remote-board");
    let start = Instant::now();
    while d.request(r#"{"cmd":"snapshot"}"#)["ok"] != true {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut s = d.connect();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    writeln!(s, r#"{{"cmd":"subscribe","kind":"remote_board"}}"#).unwrap();
    let mut reader = BufReader::new(s.try_clone().unwrap());

    // Desktop toggle must not emit to remote_board.
    let _ = d.request(r#"{"cmd":"show","tab":"storage"}"#);

    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let first: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(first["event"], "snapshot", "{first}");
    assert!(first["snapshot"]["limits"].is_object(), "{first}");
    let t0 = Instant::now();
    line.clear();
    reader.read_line(&mut line).unwrap();
    let second: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(second["event"], "snapshot", "{second}");
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "remote_board did not elevate to 1s cadence: {:?}",
        t0.elapsed()
    );

    // Dropping the watcher lets the daemon drop back cleanly and stay healthy.
    drop(reader);
    drop(s);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(d.request(r#"{"cmd":"ping"}"#)["ok"], true);
}

#[test]
fn switchyard_fleet_discovery_proxy_and_focus_watch() {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let root = std::env::temp_dir().join(format!("rh-sy-mock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let yard_sock = root.join("yard.sock");
    let listener = UnixListener::bind(&yard_sock).unwrap();

    let watches = Arc::new(AtomicUsize::new(0));
    let watches_srv = watches.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let w = watches_srv.clone();
            std::thread::spawn(move || {
                let Ok(read_half) = stream.try_clone() else {
                    return;
                };
                let mut writer = stream;
                for line in BufReader::new(read_half).lines().map_while(Result::ok) {
                    let Ok(req) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    match req["cmd"].as_str() {
                        // As Switchyard 0.16 does: it has no `peers`, says so,
                        // and keeps the connection.
                        Some("subscribe") if req["kind"] == "peers" => {
                            let _ = writeln!(
                                writer,
                                r#"{{"ok":false,"version":2,"error":"bad request: unknown variant `peers`"}}"#
                            );
                        }
                        Some("subscribe") if req["kind"] == "snapshot" => {
                            let snap = serde_json::json!({
                                "event": "snapshot",
                                "peers": [{
                                    "name": "rime",
                                    "host": "yard@192.168.1.51",
                                    "state": "up",
                                    "health": {
                                        "proto": 1,
                                        "host": {"name": "rime", "os": "TrueNAS", "kernel": "6.12", "uptime": 500.0},
                                        "lamp": {
                                            "level": "heads-up",
                                            "reasons": [{"level": "heads-up", "rank": 0, "text": "Iceberg warm", "tab": "storage", "key": "drive:sda"}],
                                            "acked": [], "unwatched": [], "blind": false
                                        },
                                        "session": null,
                                        "now": rh_core::now()
                                    }
                                }]
                            });
                            let _ = writeln!(writer, "{snap}");
                            let _ = writer.flush();
                            std::thread::sleep(Duration::from_secs(15));
                        }
                        Some("peer_rh_call") => {
                            let fake_snap = serde_json::json!({
                                "host": {"name": "rime", "os": "TrueNAS", "kernel": "6.12", "uptime": 500.0},
                                "machine": {"cpu": {"model": "Xeon", "threads": 8, "usage": 12.0, "history": []}, "memory": {"total": 1000, "available": 500, "swap_total": 0, "swap_used": 0, "history": []}, "pressure": {}, "gpus": []},
                                "disks": [], "apps": [], "lamp": {"level": "calm", "reasons": [], "acked": [], "unwatched": [], "blind": false},
                                "now": rh_core::now()
                            });
                            let reply = serde_json::json!({"ok": true, "rh": {"ok": true, "snapshot": fake_snap}});
                            let _ = writeln!(writer, "{reply}");
                            let _ = writer.flush();
                        }
                        Some("peer_rh_watch") => {
                            w.fetch_add(1, Ordering::SeqCst);
                            let _ = writeln!(writer, r#"{{"ok":true}}"#);
                            let fake_snap = serde_json::json!({
                                "host": {"name": "rime", "os": "TrueNAS", "kernel": "6.12", "uptime": 501.0},
                                "machine": {"cpu": {"model": "Xeon", "threads": 8, "usage": 25.0, "history": []}, "memory": {"total": 1000, "available": 400, "swap_total": 0, "swap_used": 0, "history": []}, "pressure": {}, "gpus": []},
                                "disks": [], "apps": [], "lamp": {"level": "calm", "reasons": [], "acked": [], "unwatched": [], "blind": false},
                                "now": rh_core::now()
                            });
                            let _ = writeln!(
                                writer,
                                "{}",
                                serde_json::json!({"event": "rh_snapshot", "snap": fake_snap})
                            );
                            let _ = writer.flush();
                            std::thread::sleep(Duration::from_secs(15));
                        }
                        _ => {}
                    }
                }
            });
        }
    });

    let cfg = format!(
        "[remote]\nswitchyard = true\nswitchyard_socket = \"{}\"\n",
        yard_sock.display()
    );
    let d = Daemon::with_config("sy-fleet", &cfg);
    let start = Instant::now();
    loop {
        let s = d.request(r#"{"cmd":"snapshot"}"#);
        if s["snapshot"]["remotes"]
            .as_array()
            .is_some_and(|a| a.iter().any(|h| h["name"] == "rime" && h["online"] == true))
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{s}");
        std::thread::sleep(Duration::from_millis(100));
    }

    // Proxied Snapshot request returns rime's snapshot.
    let remote = d.request(r#"{"cmd":"snapshot","full":true,"host":"rime"}"#);
    assert_eq!(remote["ok"], true, "{remote}");
    assert_eq!(remote["snapshot"]["host"]["name"], "rime", "{remote}");

    // Subscribe as board, focus rime, receive RemoteSnapshot, then clear focus.
    let mut b = d.connect();
    b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    writeln!(b, r#"{{"cmd":"subscribe","kind":"board"}}"#).unwrap();
    let mut br = BufReader::new(b);
    assert_eq!(d.request(r#"{"cmd":"focus","host":"rime"}"#)["ok"], true);
    let mut got_remote = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let mut line = String::new();
        if br.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["event"] == "remote_snapshot" && v["host"] == "rime" {
            got_remote = true;
            break;
        }
    }
    assert!(got_remote, "never received remote_snapshot event");
    assert!(watches.load(Ordering::SeqCst) >= 1);
    assert_eq!(d.request(r#"{"cmd":"focus","host":null}"#)["ok"], true);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn smart_history_request_returns_saved_history() {
    let d = Daemon::start("smart-hist");
    let sample = rh_core::smart::SmartHistory {
        drives: vec![rh_core::smart::DriveSeries {
            id: "nvme-test-1".into(),
            name: "nvme0n1".into(),
            model: Some("Test NVMe".into()),
            samples: vec![rh_core::smart::SmartSample {
                at: 1_798_588_800.0,
                day: "2026-12-30".into(),
                bytes_written: Some(1_024_000_000),
                wear: Some(4.0),
                spare: Some(100.0),
                temp: Some(36.0),
                ..Default::default()
            }],
        }],
    };
    let hist_file = d.root.join("state/smart-history.json");
    sample.save(&hist_file).unwrap();
    let reply = d.request(r#"{"cmd":"smart_history"}"#);
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["smart_history"]["drives"][0]["id"], "nvme-test-1");
    assert_eq!(
        reply["smart_history"]["drives"][0]["samples"][0]["bytes_written"],
        1_024_000_000
    );
}
