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
use rh_core::run::{next_at, parse_hhmm, Transcript};
use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::time::Instant;

static STOP: AtomicBool = AtomicBool::new(false);
static WINCH: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::Relaxed);
}

fn install_stop_signals() {
    STOP.store(false, Ordering::SeqCst);
    WINCH.store(false, Ordering::Relaxed);
    // SAFETY: signal handlers only set atomic bools, and `sa` is initialized via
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
        let mut sw: libc::sigaction = std::mem::zeroed();
        sw.sa_sigaction = on_winch as *const () as usize;
        sw.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sw.sa_mask);
        libc::sigaction(libc::SIGWINCH, &sw, std::ptr::null_mut());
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
        libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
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

fn on_path(program: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|d| d.join(program).is_file())
}

/// The terminal to open: the configured one, `$TERMINAL`, else the first
/// one installed.
fn terminal(cfg: &Config) -> Option<String> {
    let set = |s: String| (!s.trim().is_empty()).then(|| s.trim().to_string());
    set(cfg.updates.terminal.clone())
        .or_else(|| std::env::var("TERMINAL").ok().and_then(set))
        .or_else(|| {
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
            .find(|t| on_path(t))
            .map(String::from)
        })
}

/// The arguments that open `program` in `term` with a window class.
fn terminal_args(term: &str, class: &str, program: &[String]) -> Vec<String> {
    let name = Path::new(term)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out: Vec<String> = match name.as_str() {
        "kitty" | "alacritty" => vec!["--class".into(), class.into(), "-e".into()],
        "foot" => vec![format!("--app-id={class}")],
        "ghostty" => vec![format!("--class={class}"), "-e".into()],
        "wezterm" => vec!["start".into(), "--class".into(), class.into(), "--".into()],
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
    let mut program = vec![
        paths::rh().to_string_lossy().into_owned(),
        "updates".into(),
        "run".into(),
    ];
    program.extend(after_args(&when));
    open_terminal(
        WINDOW_CLASS,
        "System update, started from Roundhouse",
        &program,
    )?;
    Ok(0)
}

/// Opens a terminal running `program`, in a window of the class `class`.
pub fn open_terminal(class: &str, about: &str, program: &[String]) -> Result<()> {
    let term = terminal(&Config::load().0).ok_or_else(|| {
        anyhow!("no terminal found; set `terminal` under [updates] in the config")
    })?;
    let args = terminal_args(&term, class, program);
    if !open_scoped(&term, about, &args) {
        detach(Command::new(&term).args(&args))
            .spawn()
            .with_context(|| format!("cannot open {term}"))?;
    }
    Ok(())
}

/// Opens the terminal in a scope of its own, or says it could not. As a plain
/// child it is in the cgroup of whoever asked: the drawer's, so the bar's,
/// and an update that ends by restarting the bar would kill itself first.
fn open_scoped(term: &str, about: &str, args: &[String]) -> bool {
    let mut c = Command::new("systemd-run");
    c.args([
        "--user",
        "--scope",
        "--collect",
        "--quiet",
        &format!("--description={about}"),
        "--",
        term,
    ])
    .args(args);
    let Ok(mut child) = detach(&mut c).spawn() else {
        return false;
    };
    // systemd-run becomes the terminal, so one that ends badly right away is
    // systemd refusing (no user manager).
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(400) {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    true
}

/// The terminal's environment, with no pipes to hold and its own session, so
/// closing the drawer that asked leaves it open.
fn detach(c: &mut Command) -> &mut Command {
    c.env("ROUNDHOUSE_UPDATE_WINDOW", WINDOW_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        use std::os::unix::process::CommandExt;
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    }
}

fn focus_targets<F>(targets: &[bar_anchor::WindowTarget], mut focus_fn: F) -> bool
where
    F: FnMut(&bar_anchor::WindowTarget) -> std::result::Result<(), bar_anchor::WmError>,
{
    for target in targets {
        match focus_fn(target) {
            Ok(()) => return true,
            Err(bar_anchor::WmError::NotFound(_)) => continue,
            Err(_) => return false,
        }
    }
    false
}

/// Brings a run's terminal forward: by the class Roundhouse gave it, else by
/// the pid of each process above the watcher.
pub fn focus(r: &UpdateRun) -> bool {
    let mut targets = vec![];
    if !r.window.is_empty() {
        targets.push(bar_anchor::WindowTarget::AppId(r.window.clone()));
    }
    let mut pid = parent(r.pid);
    while let Some(p) = pid.filter(|p| *p > 1) {
        targets.push(bar_anchor::WindowTarget::Pid(i64::from(p)));
        pid = parent(p);
    }
    focus_targets(&targets, bar_anchor::focus)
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

/// Reads `(ppid, utime+stime)` from raw `/proc/<pid>/stat` bytes without
/// failing on non-UTF-8 comm names or allocating a Vec.
fn parse_stat_ppid_ticks(bytes: &[u8]) -> Option<(u32, u64)> {
    let close = bytes.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(&bytes[close + 1..]).ok()?;
    let mut it = rest.split_whitespace();
    let _state = it.next()?;
    let ppid = it.next()?.parse::<u32>().ok()?;
    let mut it = it.skip(9);
    let utime = it.next()?.parse::<u64>().ok()?;
    let stime = it.next()?.parse::<u64>().ok()?;
    Some((ppid, utime + stime))
}

/// Every process's parent and CPU ticks, from `/proc`.
fn processes() -> HashMap<u32, (u32, u64)> {
    let mut out = HashMap::new();
    let mut buf = [0u8; 512];
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(bytes) = name.to_str().map(str::as_bytes) else {
            continue;
        };
        if bytes.is_empty() || !bytes.iter().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = std::str::from_utf8(bytes).unwrap_or("").parse::<u32>() else {
            continue;
        };
        if let Ok(mut f) = std::fs::File::open(format!("/proc/{pid}/stat")) {
            use std::io::Read;
            let mut used = 0;
            while used < buf.len() {
                match f.read(&mut buf[used..]) {
                    Ok(0) => break,
                    Ok(n) => used += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if let Some(v) = parse_stat_ppid_ticks(&buf[..used]) {
                out.insert(pid, v);
            }
        }
    }
    out
}

/// Walks the process subtree rooted at `root` via `/proc/<pid>/task/<tid>/children`.
/// Returns `None` if `children` is unavailable on any visited task so the caller
/// can fall back to scanning `/proc`.
fn subtree_pids(root: u32) -> Option<Vec<u32>> {
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() {
        let pid = out[i];
        i += 1;
        let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
        let mut saw_any = false;
        for te in tasks.flatten() {
            let tid = te.file_name();
            let Some(tid_s) = tid.to_str() else {
                continue;
            };
            let text =
                std::fs::read_to_string(format!("/proc/{pid}/task/{tid_s}/children")).ok()?;
            saw_any = true;
            for tok in text.split_whitespace() {
                if let Ok(child) = tok.parse::<u32>() {
                    if !out.contains(&child) {
                        out.push(child);
                    }
                }
            }
        }
        if !saw_any {
            return None;
        }
    }
    Some(out)
}

fn read_pid_ticks(pid: u32) -> Option<u64> {
    let mut buf = [0u8; 512];
    let mut f = std::fs::File::open(format!("/proc/{pid}/stat")).ok()?;
    use std::io::Read;
    let mut used = 0;
    while used < buf.len() {
        match f.read(&mut buf[used..]) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(parse_stat_ppid_ticks(&buf[..used])?.1)
}

fn has_tty_fd(pid: u32) -> bool {
    let fd_dir = format!("/proc/{pid}/fd");
    if std::fs::read_link(format!("{fd_dir}/0"))
        .ok()
        .is_some_and(|t| {
            let s = t.to_string_lossy();
            s.starts_with("/dev/pts/") || s.starts_with("/dev/tty")
        })
    {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(&fd_dir) else {
        // Unreadable (for example a root-owned sudo prompt): keep wait_woken.
        return true;
    };
    entries.flatten().any(|e| {
        std::fs::read_link(e.path())
            .ok()
            .is_some_and(|t| t == Path::new("/dev/tty"))
    })
}

/// The command's processes: CPU ticks used by all of them, and (when
/// `check_tty` is true) whether one of them sleeps reading a terminal.
fn tree(root: u32, check_tty: bool) -> (u64, bool) {
    let pids = if let Some(sub) = subtree_pids(root) {
        let mut ticks = 0u64;
        for &p in &sub {
            ticks += read_pid_ticks(p).unwrap_or(0);
        }
        (ticks, sub)
    } else {
        let all = processes();
        let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
        for (pid, (ppid, _)) in &all {
            kids.entry(*ppid).or_default().push(*pid);
        }
        let mut ticks = 0u64;
        let mut sub = vec![root];
        let mut i = 0;
        while i < sub.len() {
            let p = sub[i];
            i += 1;
            if let Some((_, t)) = all.get(&p) {
                ticks += t;
            }
            if let Some(ch) = kids.get(&p) {
                sub.extend(ch.iter().copied());
            }
        }
        (ticks, sub)
    };
    let (ticks, sub) = pids;
    let mut reads = false;
    if check_tty {
        for p in sub {
            let is_reading = std::fs::read_to_string(format!("/proc/{p}/wchan")).is_ok_and(|w| {
                let w = w.trim();
                w.contains("tty_read") || (w == "wait_woken" && has_tty_fd(p))
            });
            if is_reading {
                reads = true;
                break;
            }
        }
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
            let name = e.file_name();
            if name.to_str().is_some_and(|n| n.ends_with(".slice"))
                && e.file_type().is_ok_and(|ft| ft.is_dir())
            {
                dirs.push(e.path());
            }
        }
    }
    let mut jobs = vec![];
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name_os = e.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            let Some((key, label)) = rh_core::collect::apps::switchyard_job(name) else {
                continue;
            };
            if e.file_type().is_ok_and(|ft| ft.is_dir()) && cgroup_populated(&e.path()) {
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
    let mut log = paths::open_private_append(&log_path)
        .ok()
        .map(|f| std::io::BufWriter::with_capacity(64 * 1024, f));
    prune(&logs);

    let raw = Raw::on(stdin);
    let mut out = std::io::stdout().lock();
    let mut t = Transcript::default();
    let mut buf = [0u8; 8192];
    let (mut last_out, mut last_busy) = (rh_core::now(), rh_core::now());
    let mut ticks = 0;
    let mut stdin_open = true;
    let mut master_open = true;
    let mut checked = 0.0;
    let mut last_wait_check = 0.0;
    let status = loop {
        let mut fds = [
            libc::pollfd {
                fd: if master_open { master.as_raw_fd() } else { -1 },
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
            if let Some(l) = log.as_mut() {
                let _ = l.flush();
            }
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
            } else if n == 0
                || (n < 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                    && fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0)
            {
                master_open = false;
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
        let now = rh_core::now();
        let master_hup = fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0;
        if master_hup || now - last_wait_check >= 1.0 {
            last_wait_check = now;
            if let Ok(Some(st)) = child.try_wait() {
                // Whatever it printed last.
                if master_open {
                    loop {
                        let mut p = libc::pollfd {
                            fd: master.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let pr = unsafe { libc::poll(&mut p, 1, 50) };
                        if pr < 0 {
                            if std::io::Error::last_os_error().kind()
                                == std::io::ErrorKind::Interrupted
                            {
                                continue;
                            }
                            break;
                        }
                        if pr == 0 {
                            break;
                        }
                        let n = unsafe {
                            libc::read(master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                        };
                        if n < 0 {
                            if std::io::Error::last_os_error().kind()
                                == std::io::ErrorKind::Interrupted
                            {
                                continue;
                            }
                            break;
                        }
                        if n == 0 {
                            break;
                        }
                        let b = &buf[..n as usize];
                        let _ = out.write_all(b);
                        if let Some(l) = log.as_mut() {
                            let _ = l.write_all(b);
                        }
                        t.feed(b);
                    }
                }
                let _ = out.flush();
                if let Some(l) = log.as_mut() {
                    let _ = l.flush();
                }
                break st;
            }
        }
        if WINCH.swap(false, Ordering::Relaxed) {
            if let Some(w) = winsize(stdin) {
                unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &w) };
            }
        }
        if now - checked < 1.0 {
            continue;
        }
        checked = now;
        if let Some(l) = log.as_mut() {
            let _ = l.flush();
        }
        let quiet = now - last_out;
        let check_tty =
            quiet >= rh_core::run::WAIT_AFTER && now - last_busy >= rh_core::run::IDLE_FOR;
        let (used, reads) = tree(child.id(), check_tty);
        if used != ticks {
            ticks = used;
            last_busy = now;
        }
        let idle = now - last_busy;
        let waits = quiet >= rh_core::run::WAIT_AFTER
            && idle >= rh_core::run::IDLE_FOR
            && (reads || t.has_tail());
        let mut dirty = false;
        if r.step != t.step {
            r.step.clear();
            r.step.push_str(&t.step);
            dirty = true;
        }
        if waits {
            let asks = t.asks();
            if r.state != RunState::Waiting {
                r.waiting_since = now;
                r.state = RunState::Waiting;
                dirty = true;
            }
            if r.asks != asks {
                r.asks = asks;
                dirty = true;
            }
        } else if r.state != RunState::Running || !r.asks.is_empty() || r.waiting_since != 0.0 {
            r.state = RunState::Running;
            r.asks.clear();
            r.waiting_since = 0.0;
            dirty = true;
        }
        if dirty {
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
        (RunState::Finished, _) => {
            say("The update finished.");
            reload_lamproom_session();
        }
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

/// Restarts the Lamproom apps this update replaced, so none keeps running
/// its old code. The update is already done: nothing here fails it.
fn reload_lamproom_session() {
    // A dev build or a test never touches the real session.
    if std::env::var_os("ROUNDHOUSE_RUNTIME_DIR").is_some_and(|d| !d.is_empty()) {
        return;
    }
    const RELOAD: [&str; 4] = ["lamproom", "session", "reload", "--upgraded"];
    if !on_path(RELOAD[0]) {
        say("Warning: lamproom is not installed, so apps this update replaced keep running their old version until you restart them.");
        return;
    }
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if rh_core::collect::updates::Reader::default()
        .sample(&kernel, false)
        .reboot
        .is_some()
    {
        say("A reboot is due, and that restarts the Lamproom apps too.");
        return;
    }
    say("Restarting the Lamproom apps this update replaced.");
    // In a unit of its own: the reload restarts Roundhouse and the bar, and
    // closing this window must not stop it half way.
    let ran = Command::new("systemd-run")
        .args([
            "--user",
            "--collect",
            "--quiet",
            "--wait",
            "--slice=background.slice",
            "--unit=lamproom-post-update-reload",
            "--property=RuntimeMaxSec=300",
            "--",
        ])
        .args(RELOAD)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match ran {
        Ok(s) if s.success() => say("They run the new version now."),
        Ok(_) => say("Warning: `lamproom session reload --upgraded` failed; see `journalctl --user -u lamproom-post-update-reload`."),
        Err(e) => say(&format!(
            "Warning: `lamproom session reload --upgraded` did not run: {e}"
        )),
    }
}

/// `rh updates log`: how recent runs ended.
pub fn log(json: bool) -> Result<i32> {
    let runs: Vec<UpdateRun> = if json {
        let text = std::fs::read_to_string(paths::runs_file()).unwrap_or_default();
        text.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    } else {
        // Read backwards with doubling chunk sizes to parse only the last 20 entries.
        use std::io::{Read, Seek, SeekFrom};
        let mut out = Vec::with_capacity(20);
        if let Ok(mut f) = std::fs::File::open(paths::runs_file()) {
            let mut pos = f.metadata().map(|m| m.len()).unwrap_or(0);
            let mut tail = Vec::new();
            let mut step = 8192usize;
            while pos > 0 && out.len() < 20 {
                let take = pos.min(step as u64) as usize;
                pos -= take as u64;
                let prev_len = tail.len();
                tail.resize(prev_len + take, 0);
                if prev_len > 0 {
                    tail.copy_within(..prev_len, take);
                }
                if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut tail[..take]).is_err()
                {
                    break;
                }
                let slice = if pos == 0 {
                    &tail[..]
                } else if let Some(nl) = tail.iter().position(|&b| b == b'\n') {
                    &tail[nl + 1..]
                } else {
                    step = (step * 2).min(1024 * 1024);
                    continue;
                };
                for line in slice.rsplit(|&b| b == b'\n') {
                    if line.is_empty() {
                        continue;
                    }
                    if let Ok(r) = serde_json::from_slice::<UpdateRun>(line) {
                        out.push(r);
                        if out.len() >= 20 {
                            break;
                        }
                    }
                }
                if pos == 0 {
                    tail.clear();
                } else if let Some(nl) = tail.iter().position(|&b| b == b'\n') {
                    tail.truncate(nl);
                }
                step = 8192;
            }
            if out.len() < 20 && !tail.is_empty() {
                if let Ok(r) = serde_json::from_slice::<UpdateRun>(&tail) {
                    out.push(r);
                }
            }
        }
        out
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&runs)?);
        return Ok(0);
    }
    if runs.is_empty() {
        println!("No update run has ended yet. `rh updates start` opens one in a terminal.");
    }
    let now = rh_core::now();
    for r in runs.iter().take(20) {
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
            terminal_args("kitty", WINDOW_CLASS, &p),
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
            terminal_args("/usr/bin/foot", WINDOW_CLASS, &p)[0],
            format!("--app-id={WINDOW_CLASS}")
        );
        assert_eq!(terminal_args("xterm", WINDOW_CLASS, &p)[0], "-e");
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
    fn focus_targets_advances_only_on_not_found() {
        use bar_anchor::{WindowTarget, WmError};
        let targets = vec![
            WindowTarget::AppId(WINDOW_CLASS.into()),
            WindowTarget::Pid(42),
        ];

        // Hit on AppId stops after the first call.
        let mut calls = vec![];
        assert!(focus_targets(&targets, |t| {
            calls.push(t.clone());
            Ok(())
        }));
        assert_eq!(calls, [WindowTarget::AppId(WINDOW_CLASS.into())]);

        // NotFound on AppId advances to Pid(42).
        let mut calls = vec![];
        assert!(focus_targets(&targets, |t| {
            calls.push(t.clone());
            if calls.len() == 1 {
                Err(WmError::NotFound("no match".into()))
            } else {
                Ok(())
            }
        }));
        assert_eq!(calls, targets);

        // All targets NotFound tries every target and returns false.
        let mut calls = vec![];
        assert!(!focus_targets(&targets, |t| {
            calls.push(t.clone());
            Err(WmError::NotFound("no match".into()))
        }));
        assert_eq!(calls, targets);

        // Non-NotFound errors abort immediately after 1 call.
        for err in [WmError::NoCompositor, WmError::Ipc("boom".into())] {
            let mut calls = vec![];
            assert!(!focus_targets(&targets, |t| {
                calls.push(t.clone());
                Err(err.clone())
            }));
            assert_eq!(calls.len(), 1);
        }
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
