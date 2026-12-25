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
use std::time::Duration;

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

/// Brings a run's terminal forward: by the class Roundhouse gave it, else by
/// the pid of each process above the watcher.
pub fn focus(r: &UpdateRun) -> bool {
    let run = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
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
        Some("Hyprland") => targets.iter().any(|t| {
            // Hyprland with a Lua config takes a dispatcher expression;
            // older ones take the dispatcher's name.
            let lua = format!("hl.dsp.focus({{ window = \"{t}\" }})");
            match run("hyprctl", &["dispatch", &lua]) {
                Some(out) if !out.contains("error") && !out.contains("not found") => true,
                Some(out) if out.contains("not found") => false,
                _ => run("hyprctl", &["dispatch", "focuswindow", t])
                    .is_some_and(|o| o.trim() == "ok"),
            }
        }),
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
            crit.iter().any(|c| run("swaymsg", &[c]).is_some())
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
                w.contains("tty_read") || w == "wait_woken"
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
/// wait was cut short.
fn queue(r: &mut UpdateRun, when: &After) -> bool {
    match *when {
        After::Now => true,
        After::At(h, m) => {
            let at = next_at(rh_core::now(), h, m);
            r.after = format!("{h:02}:{m:02}");
            save(r);
            say(&format!(
                "Updating at {}. Close this window to call it off.",
                r.after
            ));
            while rh_core::now() < at {
                std::thread::sleep(Duration::from_secs_f64(
                    (at - rh_core::now()).clamp(0.1, 30.0),
                ));
            }
            true
        }
        After::Job => {
            let mut said = String::new();
            loop {
                let job = rh_core::protocol::request(&rh_core::protocol::Request::Snapshot {
                    full: true,
                    host: None,
                })
                .ok()
                .and_then(|r| r.snapshot)
                .and_then(|s| s.job().map(String::from));
                let Some(job) = job else {
                    return true;
                };
                if job != said {
                    said = job.clone();
                    r.after = job.clone();
                    save(r);
                    say(&format!(
                        "Updating when {job} finishes. Close this window to call it off."
                    ));
                }
                std::thread::sleep(Duration::from_secs(15));
            }
        }
    }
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
    if !queue(&mut r, &when) {
        return Ok(1);
    }

    let stdin = std::io::stdin().as_raw_fd();
    let (master, slave) = pty(winsize(stdin))?;
    let mut child = spawn(&command, &slave)?;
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
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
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
    r.asks.clear();
    r.waiting_since = 0.0;
    r.state = if status.success() && r.failed.is_empty() {
        RunState::Finished
    } else {
        RunState::Failed
    };
    save(&r);
    if let Ok(mut f) = paths::open_private_append(&paths::runs_file()) {
        if let Ok(line) = serde_json::to_string(&r) {
            let _ = writeln!(f, "{line}");
        }
    }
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
}
