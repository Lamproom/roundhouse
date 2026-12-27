//! `rh updates run`: your update command in this terminal, watched. It runs
//! on a pseudo-terminal of its own, so everything it prints passes through
//! here on its way to the screen: the step it is on, the question it stops
//! at, and how it ended go to `update-run.json`, which the daemon reads.
//! `rh updates start` opens a terminal that runs it.

use anyhow::{anyhow, Context, Result};
use rh_core::collect::updates::start_ticks;
use rh_core::config::Config;
use rh_core::model::{RunState, UpdateRun};
use rh_core::paths;
use rh_core::run::{next_at, parse_hhmm, waiting, Transcript};
use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_stop_signals() {
    STOP.store(false, Ordering::SeqCst);
    // SAFETY: `on_stop` only sets an atomic bool, and `sa` is initialized via
    // `sigemptyset` before registration. `sa_flags = 0` avoids `SA_RESTART` so
    // `poll()` wakes immediately on SIGHUP/SIGTERM/SIGINT.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_stop as *const () as usize;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

fn restore_stop_signals() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

/// Sleeps up to `secs` in 0.5 s increments, returning false if a stop signal arrives.
fn sleep_or_stop(secs: f64) -> bool {
    let mut left = secs.max(0.0);
    while left > 0.0 {
        if STOP.load(Ordering::SeqCst) {
            return false;
        }
        let step = left.min(0.5);
        std::thread::sleep(Duration::from_secs_f64(step));
        left -= step;
    }
    !STOP.load(Ordering::SeqCst)
}

/// The class Roundhouse gives the terminal it opens, so a click can find it.
pub const WINDOW_CLASS: &str = "roundhouse-update";

/// Logs of this many runs are kept.
const KEEP_LOGS: usize = 10;

/// What a run waits for before it starts.
pub enum After {
    Now,
    /// The Switchyard job running now.
    Job,
    /// The next time the clock reads this.
    At(u32, u32),
}

pub fn after(args: &[String]) -> Result<After> {
    let at = crate::cli::value(args, "--at");
    match (crate::cli::flag(args, "--after-job"), at) {
        (true, Some(_)) => Err(anyhow!("give --after-job or --at, not both")),
        (true, None) => Ok(After::Job),
        (false, Some(t)) => parse_hhmm(&t)
            .map(|(h, m)| After::At(h, m))
            .ok_or_else(|| anyhow!("--at takes a time of day such as 03:00, not `{t}`")),
        (false, None) => Ok(After::Now),
    }
}

fn after_args(a: &After) -> Vec<String> {
    match a {
        After::Now => vec![],
        After::Job => vec!["--after-job".into()],
        After::At(h, m) => vec!["--at".into(), format!("{h:02}:{m:02}")],
    }
}

/// The run on record, if its watcher still runs.
pub fn live() -> Option<UpdateRun> {
    let r: UpdateRun =
        serde_json::from_str(&std::fs::read_to_string(paths::run_file()).ok()?).ok()?;
    let same = start_ticks(r.pid).is_some_and(|s| r.pid_start == 0 || s == r.pid_start);
    (r.state.live() && r.pid != 0 && same).then_some(r)
}

/// The terminal to open: the configured one, `$TERMINAL`, else the first
/// one installed.
fn terminal(cfg: &Config) -> Option<String> {
    let set = |s: String| (!s.trim().is_empty()).then(|| s.trim().to_string());
    set(cfg.updates.terminal.clone())
        .or_else(|| std::env::var("TERMINAL").ok().and_then(set))
        .or_else(|| {
            let path = std::env::var_os("PATH").unwrap_or_default();
            [
                "kitty",
                "foot",
                "alacritty",
                "ghostty",
                "wezterm",
                "konsole",
                "gnome-terminal",
                "xterm",
            ]
            .into_iter()
            .find(|t| std::env::split_paths(&path).any(|d| d.join(t).is_file()))
            .map(String::from)
        })
}

/// The arguments that open `program` in `term` with our window class.
pub fn terminal_args(term: &str, program: &[String]) -> Vec<String> {
    let name = Path::new(term)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out: Vec<String> = match name.as_str() {
        "kitty" | "alacritty" => vec!["--class".into(), WINDOW_CLASS.into(), "-e".into()],
        "foot" => vec![format!("--app-id={WINDOW_CLASS}")],
        "ghostty" => vec![format!("--class={WINDOW_CLASS}"), "-e".into()],
        "wezterm" => vec![
            "start".into(),
            "--class".into(),
            WINDOW_CLASS.into(),
            "--".into(),
        ],
        "gnome-terminal" => vec!["--".into()],
        _ => vec!["-e".into()],
    };
    out.extend(program.iter().cloned());
    out
}

/// `rh updates start`: opens a terminal running `rh updates run`. A run
/// already under way is brought forward instead.
pub fn start(args: &[String]) -> Result<i32> {
    let when = after(args)?;
    if let Some(r) = live() {
        focus(&r);
        println!(
            "An update run is already under way: {}",
            r.text(rh_core::now())
        );
        return Ok(0);
    }
    let (cfg, _) = Config::load();
    let term = terminal(&cfg).ok_or_else(|| {
        anyhow!("no terminal found; set `terminal` under [updates] in the config")
    })?;
    let mut program = vec![
        paths::rh().to_string_lossy().into_owned(),
        "updates".into(),
        "run".into(),
    ];
    program.extend(after_args(&when));
    let mut c = Command::new(&term);
    c.args(terminal_args(&term, &program))
        .env("ROUNDHOUSE_UPDATE_WINDOW", WINDOW_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Its own session, so closing the drawer that asked leaves it open.
    unsafe {
        use std::os::unix::process::CommandExt;
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    c.spawn().with_context(|| format!("cannot open {term}"))?;
    Ok(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LuaFocus {
    Focused,
    NotFound,
    Unsupported,
}

fn parse_hypr_lua_focus(reply: &str) -> LuaFocus {
    if reply.trim() == "ok" {
        LuaFocus::Focused
    } else if reply.contains("window not found") {
        LuaFocus::NotFound
    } else {
        LuaFocus::Unsupported
    }
}

fn lua_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn hypr_focus_targets<F>(targets: &[String], mut query: F) -> bool
where
    F: FnMut(&str) -> Result<String>,
{
    let mut lua_supported = true;
    for t in targets {
        if lua_supported {
            // Hyprland with a Lua config takes a dispatcher expression;
            // older ones take the dispatcher's name. Leading `/` marks
            // empty IPC flags, matching what `hyprctl dispatch` sends.
            let cmd = format!(
                "/dispatch hl.dsp.focus({{ window = \"{}\" }})",
                lua_escape(t)
            );
            let Ok(reply) = query(&cmd) else {
                return false;
            };
            match parse_hypr_lua_focus(&reply) {
                LuaFocus::Focused => return true,
                LuaFocus::NotFound => continue,
                LuaFocus::Unsupported => lua_supported = false,
            }
        }
        let Ok(reply) = query(&format!("/dispatch focuswindow {t}")) else {
            return false;
        };
        if reply.trim() == "ok" {
            return true;
        }
    }
    false
}

/// Brings a run's terminal forward: by the class Roundhouse gave it, else by
/// the pid of each process above the watcher.
pub fn focus(r: &UpdateRun) -> bool {
    let mut targets = vec![];
    if !r.window.is_empty() {
        targets.push(format!("class:^({})$", r.window));
    }
    let mut pid = parent(r.pid);
    while let Some(p) = pid.filter(|p| *p > 1) {
        targets.push(format!("pid:{p}"));
        pid = parent(p);
    }
    match bar_anchor::compositor() {
        Some("Hyprland") => hypr_focus_targets(&targets, bar_anchor::hypr::query),
        Some("sway") => {
            let mut crit = vec![];
            if !r.window.is_empty() {
                crit.push(format!("[app_id=\"{}\"] focus", r.window));
            }
            let mut pid = parent(r.pid);
            while let Some(p) = pid.filter(|p| *p > 1) {
                crit.push(format!("[pid={p}] focus"));
                pid = parent(p);
            }
            crit.iter().any(|c| {
                Command::new("swaymsg")
                    .arg(c)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            })
        }
        _ => false,
    }
}

/// A process's parent, from `/proc/<pid>/stat`.
fn parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Every process's parent and CPU ticks, from `/proc`.
fn processes() -> HashMap<u32, (u32, u64)> {
    let mut out = HashMap::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let f: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        let num = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        // After the name: state, ppid, ... utime (14th field, index 11), stime.
        out.insert(pid, (num(1) as u32, num(11) + num(12)));
    }
    out
}

fn has_tty_fd(pid: u32) -> bool {
    let fd_dir = format!("/proc/{pid}/fd");
    let Ok(entries) = std::fs::read_dir(&fd_dir) else {
        // Unreadable (for example a root-owned sudo prompt): keep wait_woken.
        return true;
    };
    if std::fs::read_link(format!("{fd_dir}/0"))
        .ok()
        .is_some_and(|t| {
            let s = t.to_string_lossy();
            s.starts_with("/dev/pts/") || s.starts_with("/dev/tty")
        })
    {
        return true;
    }
    entries.flatten().any(|e| {
        std::fs::read_link(e.path())
            .ok()
            .is_some_and(|t| t == Path::new("/dev/tty"))
    })
}

/// The command's processes: CPU ticks used by all of them, and whether one
/// of them sleeps reading a terminal (where its `wchan` is readable).
fn tree(root: u32) -> (u64, bool) {
    let all = processes();
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, (ppid, _)) in &all {
        kids.entry(*ppid).or_default().push(*pid);
    }
    let (mut ticks, mut reads, mut todo) = (0, false, vec![root]);
    while let Some(p) = todo.pop() {
        if let Some((_, t)) = all.get(&p) {
            ticks += t;
        }
        if !reads {
            reads = std::fs::read_to_string(format!("/proc/{p}/wchan")).is_ok_and(|w| {
                let w = w.trim();
                w.contains("tty_read") || (w == "wait_woken" && has_tty_fd(p))
            });
        }
        todo.extend(kids.get(&p).into_iter().flatten());
    }
    (ticks, reads)
}

struct Raw {
    fd: RawFd,
    saved: Option<libc::termios>,
}

impl Raw {
    /// Puts the terminal into raw mode, so keys pass straight to the
    /// command's own terminal, which does the echo and Ctrl+C.
    fn on(fd: RawFd) -> Raw {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::isatty(fd) } == 0 || unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
            return Raw { fd, saved: None };
        }
        let saved = t;
        unsafe {
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(fd, libc::TCSANOW, &t);
        }
        Raw {
            fd,
            saved: Some(saved),
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(t) = self.saved {
            unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &t) };
        }
    }
}

fn winsize(fd: RawFd) -> Option<libc::winsize> {
    let mut w: libc::winsize = unsafe { std::mem::zeroed() };
    (unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut w) } == 0 && w.ws_col > 0).then_some(w)
}

/// A pseudo-terminal: (the side we read, the side the command gets).
fn pty(mut size: Option<libc::winsize>) -> Result<(OwnedFd, OwnedFd)> {
    let (mut m, mut s) = (0, 0);
    let size_ptr = size.as_mut().map_or(std::ptr::null_mut(), |w| w);
    if unsafe {
        libc::openpty(
            &mut m,
            &mut s,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            size_ptr,
        )
    } != 0
    {
        return Err(anyhow!(
            "cannot open a terminal for the command: {}",
            std::io::Error::last_os_error()
        ));
    }
    unsafe {
        libc::fcntl(m, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(s, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) })
}

fn spawn(command: &str, slave: &OwnedFd) -> Result<Child> {
    let io = || -> Result<Stdio> { Ok(Stdio::from(slave.try_clone()?)) };
    let mut c = Command::new("/bin/sh");
    c.arg("-c")
        .arg(command)
        .stdin(io()?)
        .stdout(io()?)
        .stderr(io()?);
    c.env_remove("ROUNDHOUSE_UPDATE_WINDOW");
    unsafe {
        use std::os::unix::process::CommandExt;
        c.pre_exec(|| {
            #[cfg(target_os = "macos")]
            let tiocsctty = libc::TIOCSCTTY.into();
            #[cfg(not(target_os = "macos"))]
            let tiocsctty = libc::TIOCSCTTY;
            if libc::setsid() < 0 || libc::ioctl(0, tiocsctty, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    c.spawn()
        .with_context(|| format!("cannot start `{command}`"))
}

/// Writes the record the daemon reads.
fn save(r: &UpdateRun) {
    if let Ok(b) = serde_json::to_vec(r) {
        let _ = paths::write_private(&paths::run_file(), &b);
    }
}

/// Appends one finished, failed or stopped run to `update-runs.jsonl`.
fn append_log(r: &UpdateRun) {
    if let Ok(mut f) = paths::open_private_append(&paths::runs_file()) {
        if let Ok(line) = serde_json::to_string(r) {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// If a prior run died without logging (for example SIGKILL or power loss),
/// append it as Stopped before `update-run.json` is overwritten.
fn record_abandoned() {
    let path = paths::run_file();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut prev) = serde_json::from_str::<UpdateRun>(&text) else {
        return;
    };
    if !prev.state.live() {
        return;
    }
    prev.state = RunState::Stopped;
    prev.ended = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(rh_core::now, |d| d.as_secs_f64());
    prev.asks.clear();
    prev.waiting_since = 0.0;
    append_log(&prev);
}

/// Consecutive good snapshots/cgroup polls without the locked job before starting.
const CGROUP_ABSENT_POLLS: u32 = 2;
const SNAPSHOT_ABSENT_POLLS: u32 = 3;
const MAX_DAEMON_ERRORS: u32 = 5;

fn cgroup_populated(dir: &Path) -> bool {
    if let Ok(events) = std::fs::read_to_string(dir.join("cgroup.events")) {
        return events.lines().any(|l| l.trim() == "populated 1");
    }
    std::fs::read_to_string(dir.join("cgroup.procs"))
        .is_ok_and(|p| p.lines().any(|l| !l.trim().is_empty()))
}

fn cgroup_jobs_under(user_root: &Path) -> Option<Vec<(String, String)>> {
    if !user_root.is_dir() {
        return None;
    }
    let mut dirs = vec![user_root.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(user_root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".slice"))
            {
                dirs.push(p);
            }
        }
    }
    let mut jobs = vec![];
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((key, label)) = rh_core::collect::apps::switchyard_job(name) else {
                continue;
            };
            if p.is_dir() && cgroup_populated(&p) {
                jobs.push((key, label));
            }
        }
    }
    jobs.sort();
    Some(jobs)
}

#[cfg(target_os = "linux")]
fn user_cgroup_root() -> Option<PathBuf> {
    let uid = unsafe { libc::getuid() };
    Some(PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
    )))
}

#[cfg(not(target_os = "linux"))]
fn user_cgroup_root() -> Option<PathBuf> {
    None
}

enum JobPoll {
    Cgroups {
        live: Vec<(String, String)>,
        prefer: Option<String>,
    },
    Snapshot(Option<Box<rh_core::model::Snapshot>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JobStep {
    Wait(Option<String>),
    NoDaemon,
    Go,
    Fail(&'static str),
}

#[derive(Debug, Default)]
struct JobWait {
    target_key: Option<String>,
    target_name: Option<String>,
    absent: u32,
    errors: u32,
}

impl JobWait {
    fn step(&mut self, poll: JobPoll) -> JobStep {
        match poll {
            JobPoll::Cgroups { live, prefer } => {
                self.errors = 0;
                match self.target_key.as_deref() {
                    None => {
                        if live.is_empty() {
                            return JobStep::Go;
                        }
                        let picked = prefer
                            .as_deref()
                            .and_then(|want| live.iter().find(|(_, n)| n == want))
                            .or_else(|| live.first())
                            .unwrap()
                            .clone();
                        self.target_key = Some(picked.0);
                        self.target_name = Some(picked.1.clone());
                        JobStep::Wait(Some(picked.1))
                    }
                    Some(key) => {
                        if let Some((_, name)) = live.iter().find(|(k, _)| k == key) {
                            self.absent = 0;
                            self.target_name = Some(name.clone());
                            JobStep::Wait(Some(name.clone()))
                        } else {
                            self.absent += 1;
                            if self.absent >= CGROUP_ABSENT_POLLS {
                                JobStep::Go
                            } else {
                                JobStep::Wait(self.target_name.clone())
                            }
                        }
                    }
                }
            }
            JobPoll::Snapshot(None) => {
                self.errors += 1;
                if self.target_key.is_none() && self.errors >= MAX_DAEMON_ERRORS {
                    JobStep::Fail(
                        "cannot reach the Roundhouse daemon to check for running Switchyard jobs",
                    )
                } else if self.target_key.is_none() {
                    JobStep::NoDaemon
                } else {
                    JobStep::Wait(self.target_name.clone())
                }
            }
            JobPoll::Snapshot(Some(snap)) => {
                self.errors = 0;
                match self.target_key.as_deref() {
                    None => match snap.job().map(String::from) {
                        Some(name) => {
                            self.target_key = Some(name.clone());
                            self.target_name = Some(name.clone());
                            JobStep::Wait(Some(name))
                        }
                        None => JobStep::Go,
                    },
                    Some(name) => {
                        if snap.has_job(name) {
                            self.absent = 0;
                            JobStep::Wait(Some(name.to_string()))
                        } else {
                            self.absent += 1;
                            if self.absent >= SNAPSHOT_ABSENT_POLLS {
                                JobStep::Go
                            } else {
                                JobStep::Wait(Some(name.to_string()))
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Keeps the newest logs, removes the rest.
fn prune(dir: &Path) {
    let mut logs: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .collect();
    logs.sort();
    let n = logs.len().saturating_sub(KEEP_LOGS);
    for p in &logs[..n] {
        let _ = std::fs::remove_file(p);
    }
}

fn say(text: &str) {
    // Raw mode is off by now, so a plain newline is right.
    println!("\x1b[1m[roundhouse]\x1b[0m {text}");
}

/// Sleeps until `ok` says go, keeping the record current. False when the
/// wait was cut short by a signal.
fn queue(r: &mut UpdateRun, when: &After) -> Result<bool> {
    match *when {
        After::Now => Ok(true),
        After::At(h, m) => {
            let at = next_at(rh_core::now(), h, m);
            r.after = format!("{h:02}:{m:02}");
            save(r);
            say(&format!(
                "Updating at {}. Close this window to call it off.",
                r.after
            ));
            while rh_core::now() < at {
                if !sleep_or_stop((at - rh_core::now()).clamp(0.1, 30.0)) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        After::Job => {
            let mut wait = JobWait::default();
            let mut said = String::new();
            let mut warned_daemon = false;
            let req = rh_core::protocol::Request::Snapshot {
                full: true,
                host: None,
            };
            loop {
                let cgroups = user_cgroup_root().and_then(|p| cgroup_jobs_under(&p));
                let poll = match cgroups {
                    Some(live) => {
                        let prefer = if wait.target_key.is_none() && !live.is_empty() {
                            rh_core::protocol::request_within(&req, Duration::from_secs(2))
                                .ok()
                                .filter(|rep| rep.ok)
                                .and_then(|rep| rep.snapshot)
                                .and_then(|s| s.job().map(String::from))
                        } else {
                            None
                        };
                        JobPoll::Cgroups { live, prefer }
                    }
                    None => {
                        let snap = rh_core::protocol::request_within(&req, Duration::from_secs(5))
                            .ok()
                            .filter(|rep| rep.ok)
                            .and_then(|rep| rep.snapshot);
                        JobPoll::Snapshot(snap)
                    }
                };
                match wait.step(poll) {
                    JobStep::Go => return Ok(true),
                    JobStep::Fail(msg) => return Err(anyhow!(msg)),
                    JobStep::NoDaemon => {
                        if !warned_daemon {
                            warned_daemon = true;
                            if r.after.is_empty() {
                                r.after = "Switchyard job".into();
                                save(r);
                            }
                            say("Cannot reach the Roundhouse daemon; still trying...");
                        }
                        if !sleep_or_stop(5.0) {
                            return Ok(false);
                        }
                        continue;
                    }
                    JobStep::Wait(Some(job)) => {
                        if job != said {
                            said = job.clone();
                            r.after = job.clone();
                            save(r);
                            say(&format!(
                                "Updating when {job} finishes. Close this window to call it off."
                            ));
                        }
                    }
                    JobStep::Wait(None) => {}
                }
                let pause = if wait.absent > 0 { 5.0 } else { 10.0 };
                if !sleep_or_stop(pause) {
                    return Ok(false);
                }
            }
        }
    }
}

fn fail_before_start(r: &mut UpdateRun) {
    r.state = RunState::Failed;
    r.ended = rh_core::now();
    r.asks.clear();
    r.waiting_since = 0.0;
    save(r);
    append_log(r);
    restore_stop_signals();
}

/// `rh updates run`: runs the configured command here, watched.
pub fn run(args: &[String]) -> Result<i32> {
    let when = after(args)?;
    if let Some(r) = live() {
        return Err(anyhow!(
            "an update run is already under way (pid {}): {}",
            r.pid,
            r.text(rh_core::now())
        ));
    }
    let (cfg, _) = Config::load();
    let command = cfg.updates.command.trim().to_string();
    if command.is_empty() {
        return Err(anyhow!("`command` under [updates] is empty"));
    }
    install_stop_signals();
    record_abandoned();
    let me = std::process::id();
    let now = rh_core::now();
    let logs = paths::run_logs();
    paths::ensure_state_dir(&logs)?;
    let log_path = logs.join(format!("{}.log", now as u64));
    let mut r = UpdateRun {
        state: if matches!(when, After::Now) {
            RunState::Running
        } else {
            RunState::Queued
        },
        asked: now,
        command: command.clone(),
        pid: me,
        pid_start: start_ticks(me).unwrap_or(0),
        window: std::env::var("ROUNDHOUSE_UPDATE_WINDOW").unwrap_or_default(),
        log: log_path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    save(&r);
    match queue(&mut r, &when) {
        Ok(true) => {}
        Ok(false) => {
            r.state = RunState::Stopped;
            r.ended = rh_core::now();
            r.asks.clear();
            r.waiting_since = 0.0;
            save(&r);
            append_log(&r);
            restore_stop_signals();
            return Ok(1);
        }
        Err(e) => {
            fail_before_start(&mut r);
            return Err(e);
        }
    }

    let stdin = std::io::stdin().as_raw_fd();
    let (master, slave) = match pty(winsize(stdin)) {
        Ok(pair) => pair,
        Err(e) => {
            fail_before_start(&mut r);
            return Err(e);
        }
    };
    let mut child = match spawn(&command, &slave) {
        Ok(c) => c,
        Err(e) => {
            fail_before_start(&mut r);
            return Err(e);
        }
    };
    drop(slave);
    r.state = RunState::Running;
    r.began = rh_core::now();
    r.after.clear();
    save(&r);
    let mut log = paths::open_private_append(&log_path).ok();
    prune(&logs);

    let raw = Raw::on(stdin);
    let mut out = std::io::stdout().lock();
    let mut t = Transcript::default();
    let mut buf = [0u8; 8192];
    let (mut last_out, mut last_busy) = (rh_core::now(), rh_core::now());
    let mut ticks = 0;
    let mut size = winsize(stdin);
    let mut stdin_open = true;
    let mut checked = 0.0;
    let status = loop {
        let mut fds = [
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if stdin_open { stdin } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        unsafe { libc::poll(fds.as_mut_ptr(), 2, 500) };
        if STOP.load(Ordering::SeqCst) {
            unsafe {
                libc::kill(-(child.id() as libc::pid_t), libc::SIGHUP);
            }
            drop(raw);
            drop(master);
            r.state = RunState::Stopped;
            r.ended = rh_core::now();
            r.code = None;
            r.step = t.step.clone();
            r.failed = t.failed.clone();
            r.after_summary = t.after_summary.clone();
            r.asks.clear();
            r.waiting_since = 0.0;
            save(&r);
            append_log(&r);
            return Ok(1);
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let n = unsafe { libc::read(master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let b = &buf[..n as usize];
                let _ = out.write_all(b);
                let _ = out.flush();
                if let Some(l) = log.as_mut() {
                    let _ = l.write_all(b);
                }
                t.feed(b);
                last_out = rh_core::now();
            }
        }
        if fds[1].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            stdin_open = false;
        } else if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let n = unsafe { libc::read(stdin, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                unsafe { libc::write(master.as_raw_fd(), buf.as_ptr().cast(), n as usize) };
                last_out = rh_core::now();
            } else {
                stdin_open = false;
            }
        }
        if let Ok(Some(st)) = child.try_wait() {
            // Whatever it printed last.
            loop {
                let mut p = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut p, 1, 50) } <= 0 {
                    break;
                }
                let n =
                    unsafe { libc::read(master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
                let b = &buf[..n as usize];
                let _ = out.write_all(b);
                if let Some(l) = log.as_mut() {
                    let _ = l.write_all(b);
                }
                t.feed(b);
            }
            let _ = out.flush();
            break st;
        }
        let now = rh_core::now();
        if winsize(stdin).map(|w| (w.ws_row, w.ws_col)) != size.map(|w| (w.ws_row, w.ws_col)) {
            size = winsize(stdin);
            if let Some(w) = size {
                unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &w) };
            }
        }
        if now - checked < 1.0 {
            continue;
        }
        checked = now;
        let (used, reads) = tree(child.id());
        if used != ticks {
            ticks = used;
            last_busy = now;
        }
        let waits = waiting(now - last_out, now - last_busy, &t.tail(), reads);
        let mut next = r.clone();
        next.step = t.step.clone();
        if waits {
            if r.state != RunState::Waiting {
                next.waiting_since = now;
            }
            next.state = RunState::Waiting;
            next.asks = t.asks();
        } else {
            next.state = RunState::Running;
            next.asks.clear();
            next.waiting_since = 0.0;
        }
        if next != r {
            r = next;
            save(&r);
        }
    };
    drop(raw);
    drop(master);

    use std::os::unix::process::ExitStatusExt;
    r.ended = rh_core::now();
    r.code = status.code();
    r.step = t.step.clone();
    r.failed = t.failed.clone();
    r.after_summary = t.after_summary.clone();
    r.asks.clear();
    r.waiting_since = 0.0;
    r.state = if status.success() && r.failed.is_empty() {
        RunState::Finished
    } else {
        RunState::Failed
    };
    save(&r);
    append_log(&r);
    restore_stop_signals();
    println!();
    match (r.state, status.signal()) {
        (RunState::Finished, _) => say("The update finished."),
        (_, Some(sig)) => say(&format!("The update was ended by signal {sig}.")),
        _ => say(&format!("The update failed: {}", r.text(rh_core::now()))),
    }
    say(&format!("Everything it printed is in {}.", r.log));
    if unsafe { libc::isatty(stdin) } == 1 {
        say("Press Enter to close this window.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    Ok(r.code.unwrap_or(1))
}

/// `rh updates log`: how recent runs ended.
pub fn log(json: bool) -> Result<i32> {
    let text = std::fs::read_to_string(paths::runs_file()).unwrap_or_default();
    let runs: Vec<UpdateRun> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&runs)?);
        return Ok(0);
    }
    if runs.is_empty() {
        println!("No update run has ended yet. `rh updates start` opens one in a terminal.");
    }
    let now = rh_core::now();
    for r in runs.iter().rev().take(20) {
        let p = rh_core::printable;
        println!(
            "{}  {}",
            rh_core::clock(r.began.max(r.asked)),
            p(&r.text(now))
        );
    }
    if let Some(r) = live() {
        println!("now           {}", rh_core::printable(&r.text(now)));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_get_the_window_class() {
        let p = vec!["/usr/bin/rh".to_string(), "updates".into(), "run".into()];
        assert_eq!(
            terminal_args("kitty", &p),
            [
                "--class",
                WINDOW_CLASS,
                "-e",
                "/usr/bin/rh",
                "updates",
                "run"
            ]
        );
        assert_eq!(
            terminal_args("/usr/bin/foot", &p)[0],
            format!("--app-id={WINDOW_CLASS}")
        );
        assert_eq!(terminal_args("xterm", &p)[0], "-e");
    }

    #[test]
    fn when_to_start() {
        let a = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(matches!(after(&a("run")), Ok(After::Now)));
        assert!(matches!(after(&a("run --after-job")), Ok(After::Job)));
        assert!(matches!(after(&a("run --at 03:30")), Ok(After::At(3, 30))));
        assert!(after(&a("run --at 3pm")).is_err());
        assert!(after(&a("run --at 03:00 --after-job")).is_err());
    }

    #[test]
    fn parse_hypr_lua_focus_classifies_replies() {
        assert_eq!(parse_hypr_lua_focus("ok"), LuaFocus::Focused);
        assert_eq!(parse_hypr_lua_focus("ok\n"), LuaFocus::Focused);
        assert_eq!(
            parse_hypr_lua_focus("warning: =[C]:-1: hl.focus: window not found"),
            LuaFocus::NotFound
        );
        assert_eq!(
            parse_hypr_lua_focus("warning: =[C]:-1: hl.focus: window not found\n"),
            LuaFocus::NotFound
        );
        assert_eq!(
            parse_hypr_lua_focus("Invalid dispatcher"),
            LuaFocus::Unsupported
        );
        assert_eq!(
            parse_hypr_lua_focus("Invalid dispatcher\n"),
            LuaFocus::Unsupported
        );
        assert_eq!(
            parse_hypr_lua_focus("error: bad syntax"),
            LuaFocus::Unsupported
        );
        assert_eq!(parse_hypr_lua_focus(""), LuaFocus::Unsupported);
    }

    #[test]
    fn hypr_focus_targets_uses_ipc_and_falls_back_cleanly() {
        let targets = vec![format!("class:^({WINDOW_CLASS})$"), "pid:42".to_string()];

        // Lua hit stops after the first call.
        let mut calls = vec![];
        assert!(hypr_focus_targets(&targets, |cmd| {
            calls.push(cmd.to_string());
            Ok("ok".into())
        }));
        assert_eq!(
            calls,
            [format!(
                "/dispatch hl.dsp.focus({{ window = \"class:^({WINDOW_CLASS})$\" }})"
            )]
        );

        // Lua not-found advances to the next target without calling focuswindow.
        let mut calls = vec![];
        assert!(hypr_focus_targets(&targets, |cmd| {
            calls.push(cmd.to_string());
            if calls.len() == 1 {
                Ok("warning: =[C]:-1: hl.focus: window not found".into())
            } else {
                Ok("ok".into())
            }
        }));
        assert_eq!(
            calls,
            [
                format!("/dispatch hl.dsp.focus({{ window = \"class:^({WINDOW_CLASS})$\" }})"),
                "/dispatch hl.dsp.focus({ window = \"pid:42\" })".to_string(),
            ]
        );

        // Pre-Lua Hyprland falls back to focuswindow and skips Lua on later targets.
        let mut calls = vec![];
        assert!(hypr_focus_targets(&targets, |cmd| {
            calls.push(cmd.to_string());
            match calls.len() {
                1 => Ok("Invalid dispatcher".into()),
                2 => Ok("Window not found".into()),
                _ => Ok("ok".into()),
            }
        }));
        assert_eq!(
            calls,
            [
                format!("/dispatch hl.dsp.focus({{ window = \"class:^({WINDOW_CLASS})$\" }})"),
                format!("/dispatch focuswindow class:^({WINDOW_CLASS})$"),
                "/dispatch focuswindow pid:42".to_string(),
            ]
        );

        // Pre-Lua Hyprland hit on first target.
        let mut calls = vec![];
        assert!(hypr_focus_targets(&targets, |cmd| {
            calls.push(cmd.to_string());
            if calls.len() == 1 {
                Ok("Invalid dispatcher".into())
            } else {
                Ok("ok".into())
            }
        }));
        assert_eq!(
            calls,
            [
                format!("/dispatch hl.dsp.focus({{ window = \"class:^({WINDOW_CLASS})$\" }})"),
                format!("/dispatch focuswindow class:^({WINDOW_CLASS})$"),
            ]
        );

        // Socket error aborts immediately without fallback or more targets.
        let mut calls = vec![];
        assert!(!hypr_focus_targets(&targets, |cmd| {
            calls.push(cmd.to_string());
            Err(anyhow!("socket closed"))
        }));
        assert_eq!(calls.len(), 1);

        // Backslashes and quotes are escaped inside the Lua string literal.
        let mut calls = vec![];
        let tricky = vec!["class:^(a\"b\\c)$".to_string()];
        assert!(hypr_focus_targets(&tricky, |cmd| {
            calls.push(cmd.to_string());
            Ok("ok".into())
        }));
        assert_eq!(
            calls,
            ["/dispatch hl.dsp.focus({ window = \"class:^(a\\\"b\\\\c)$\" })"]
        );
    }

    #[test]
    fn cgroup_jobs_read_populated_units_and_keep_task_run_keys() {
        let root = std::env::temp_dir().join(format!("rh-cg-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let app = root.join("app.slice");
        let mk = |name: &str, events: &str| {
            let d = app.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("cgroup.events"), events).unwrap();
        };
        mk(
            "switchyard-exec_picture-disc_picture-disc-batch-1798309635571428024-build.service",
            "populated 1\nfrozen 0\n",
        );
        mk(
            "switchyard-exec_picture-disc_picture-disc-batch-2-1798269666999232655-build.service",
            "populated 1\nfrozen 0\n",
        );
        mk(
            "switchyard-exec_empty_job-99-build.service",
            "populated 0\n",
        );
        mk("switchyard-board.service", "populated 1\n");

        let jobs = cgroup_jobs_under(&root).unwrap();
        assert_eq!(jobs.len(), 2);
        assert_ne!(jobs[0].0, jobs[1].0);
        assert_eq!(jobs[0].1, "picture-disc build");
        assert_eq!(jobs[1].1, "picture-disc build");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(cgroup_jobs_under(&root), None);
    }

    #[test]
    fn job_wait_tracks_cgroup_key_across_phases_and_bounds_daemon_errors() {
        // Two concurrent picture-disc builds: locking onto one finishes when
        // it leaves even while the second stays populated.
        let mut w = JobWait::default();
        let j1 = (
            "exec_picture-disc_batch-1".to_string(),
            "picture-disc build".to_string(),
        );
        let j2 = (
            "exec_picture-disc_batch-2".to_string(),
            "picture-disc build".to_string(),
        );
        assert_eq!(
            w.step(JobPoll::Cgroups {
                live: vec![j1.clone(), j2.clone()],
                prefer: None,
            }),
            JobStep::Wait(Some("picture-disc build".into()))
        );
        assert_eq!(w.target_key.as_deref(), Some("exec_picture-disc_batch-1"));

        // Phase change build -> launch with the same key keeps waiting and updates name.
        let j1_launch = (j1.0.clone(), "picture-disc launch".to_string());
        assert_eq!(
            w.step(JobPoll::Cgroups {
                live: vec![j1_launch, j2.clone()],
                prefer: None,
            }),
            JobStep::Wait(Some("picture-disc launch".into()))
        );
        // Dropping j1 while j2 stays starts after CGROUP_ABSENT_POLLS.
        assert_eq!(
            w.step(JobPoll::Cgroups {
                live: vec![j2.clone()],
                prefer: None,
            }),
            JobStep::Wait(Some("picture-disc launch".into()))
        );
        assert_eq!(
            w.step(JobPoll::Cgroups {
                live: vec![j2],
                prefer: None,
            }),
            JobStep::Go
        );

        // Snapshot fallback when cgroups are absent: bounded retries when daemon is down.
        let mut down = JobWait::default();
        for _ in 0..MAX_DAEMON_ERRORS - 1 {
            assert_eq!(down.step(JobPoll::Snapshot(None)), JobStep::NoDaemon);
        }
        assert!(matches!(
            down.step(JobPoll::Snapshot(None)),
            JobStep::Fail(_)
        ));
    }
}
