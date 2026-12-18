//! `rh updates check`: asks the repositories, the AUR and Arch news what is
//! new, and saves the answer for the daemon to read. It runs programs and
//! uses the network, so a timer runs it and the daemon never does. It
//! installs nothing.

use anyhow::{anyhow, Result};
use rh_core::paths;
use rh_core::updates::{parse_news, parse_pending, Checked, Pending};
use std::process::{Command, Output, Stdio};

const NEWS: &str = "https://archlinux.org/feeds/news/";

fn run(cmd: &str, args: &[&str]) -> Result<Output> {
    Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => anyhow!("{cmd} is not installed"),
            _ => anyhow!("{cmd} did not run: {e}"),
        })
}

/// A failed program in one line: what it said last, else how it exited.
fn failure(cmd: &str, out: &Output) -> anyhow::Error {
    let err = String::from_utf8_lossy(&out.stderr);
    let said = err.lines().rev().find(|l| !l.trim().is_empty());
    let said = said.map_or_else(|| out.status.to_string(), |l| l.trim().to_string());
    let said = said.trim_start_matches("==> ERROR: ");
    let said = said.trim_start_matches("error: ");
    // paru repeats the cause once for each layer it passed through.
    anyhow!("{cmd} failed: {}", rh_core::truncate_chars(said, 160))
}

/// `checkupdates` syncs into a copy of the databases, so it needs no root
/// and leaves no half-synced system. It exits 2 for "nothing new".
fn repo() -> Result<Vec<Pending>> {
    let out = run("checkupdates", &["--nocolor"])
        .map_err(|e| anyhow!("{e} (it is in pacman-contrib)"))?;
    match out.status.code() {
        Some(0) => Ok(parse_pending(&String::from_utf8_lossy(&out.stdout))),
        Some(2) => Ok(vec![]),
        _ => Err(failure("checkupdates", &out)),
    }
}

/// What the AUR helper finds; nothing without one. Both helpers exit 1 for
/// "nothing new", so only a failure that says something counts as one.
fn aur() -> Result<Vec<Pending>> {
    for helper in ["paru", "yay"] {
        let Ok(out) = run(helper, &["-Qua", "--color", "never"]) else {
            continue;
        };
        let found = parse_pending(&String::from_utf8_lossy(&out.stdout));
        if !out.status.success() && found.is_empty() && !out.stderr.is_empty() {
            return Err(failure(helper, &out));
        }
        return Ok(found);
    }
    Ok(vec![])
}

fn news() -> Result<Vec<rh_core::model::News>> {
    let out = run("curl", &["-fsSL", "--max-time", "30", NEWS])?;
    if !out.status.success() {
        return Err(failure("curl", &out).context("Arch news"));
    }
    let n = parse_news(&String::from_utf8_lossy(&out.stdout));
    if n.is_empty() {
        return Err(anyhow!("Arch news: the feed holds no news"));
    }
    Ok(n)
}

/// Config files an update left beside the one you changed.
fn merge() -> Result<Vec<String>> {
    let out =
        run("pacdiff", &["--output"]).map_err(|e| anyhow!("{e} (it is in pacman-contrib)"))?;
    if !out.status.success() {
        return Err(failure("pacdiff", &out));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(rh_core::printable)
        .filter(|l| l.starts_with('/'))
        .collect())
}

pub fn check() -> Result<i32> {
    if !std::path::Path::new("/var/lib/pacman/local").is_dir() {
        return Err(anyhow!(
            "this machine has no pacman; there is nothing to check"
        ));
    }
    let file = paths::updates_file();
    // A part that fails keeps what the last check found.
    let mut c: Checked = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut errors = vec![];
    let (r, a, n, m) = std::thread::scope(|s| {
        let (r, a, n) = (s.spawn(repo), s.spawn(aur), s.spawn(news));
        let m = merge();
        let gone = || Err(anyhow!("a check stopped early"));
        (
            r.join().unwrap_or_else(|_| gone()),
            a.join().unwrap_or_else(|_| gone()),
            n.join()
                .unwrap_or_else(|_| Err(anyhow!("a check stopped early"))),
            m,
        )
    });
    fn keep<T>(slot: &mut T, got: Result<T>, errors: &mut Vec<String>) -> bool {
        match got {
            Ok(v) => {
                *slot = v;
                true
            }
            Err(e) => {
                errors.push(rh_core::printable(&format!("{e:#}")));
                false
            }
        }
    }
    if keep(&mut c.repo, r, &mut errors) {
        c.at = rh_core::now();
    }
    keep(&mut c.aur, a, &mut errors);
    keep(&mut c.news, n, &mut errors);
    keep(&mut c.merge, m, &mut errors);
    c.errors = errors;
    paths::write_private(&file, &serde_json::to_vec_pretty(&c)?)?;
    println!(
        "{} from the repositories, {} from the AUR, {} config files to merge",
        c.repo.len(),
        c.aur.len(),
        c.merge.len()
    );
    for e in &c.errors {
        eprintln!("error: {e}");
    }
    Ok(i32::from(!c.errors.is_empty()))
}
