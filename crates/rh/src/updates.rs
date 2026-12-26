//! `rh updates check`: asks the repositories, the AUR and Arch news what is
//! new, and saves the answer for the daemon to read. It runs programs and
//! uses the network, so a timer runs it and the daemon never does. It
//! installs nothing.

use anyhow::{anyhow, Result};
use rh_core::paths;
use rh_core::updates::{parse_news, parse_pending, Checked, Pending};
use std::process::{Command, Output, Stdio};

const NEWS: &str = "https://archlinux.org/feeds/news/";
/// Debian's security tracker: every bug in every package, with the version
/// that fixed it. About 17 MB compressed, fetched only when it changed.
const DEBIAN: &str = "https://security-tracker.debian.org/tracker/data/json";
/// CISA's known exploited vulnerabilities.
const KEV: &str =
    "https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json";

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

/// Downloads `url` to `path` unless the copy there is current.
fn fetch(url: &str, path: &std::path::Path, gzip: bool) -> Result<()> {
    paths::ensure_state_dir(path.parent().unwrap_or(path))?;
    let part = path.with_extension("part");
    let (p, pp) = (path.to_string_lossy(), part.to_string_lossy());
    let mut args = vec![
        "-fsSL",
        "--max-time",
        "300",
        "--remote-time",
        "-o",
        pp.as_ref(),
        "-w",
        "%{http_code}",
    ];
    if gzip {
        args.extend(["-H", "Accept-Encoding: gzip"]);
    }
    if path.is_file() {
        args.extend(["-z", p.as_ref()]);
    }
    args.push(url);
    let out = run("curl", &args)?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(failure("curl", &out));
    }
    if String::from_utf8_lossy(&out.stdout).trim() == "200" {
        std::fs::rename(&part, path)?;
    }
    let _ = std::fs::remove_file(&part);
    Ok(())
}

/// A downloaded file, unpacked when it is gzip.
fn unpack(path: &std::path::Path) -> Result<Vec<u8>> {
    let raw = std::fs::read(path)?;
    if !raw.starts_with(&[0x1f, 0x8b]) {
        return Ok(raw);
    }
    let out = run("gzip", &["-dc", &path.to_string_lossy()])?;
    if !out.status.success() {
        return Err(failure("gzip", &out));
    }
    Ok(out.stdout)
}

/// What each pending update that changes version fixes, by Debian's
/// tracker, and which of those bugs CISA lists as exploited.
fn security(pending: &[(Pending, bool)]) -> Result<rh_core::security::Checked> {
    use rh_core::security::{advisories_for, assess, debian_name, parse_kev, sid_version};
    let dir = paths::cache_dir();
    let (deb, kev) = (dir.join("debian-security.json.gz"), dir.join("kev.json"));
    let (d, k) = std::thread::scope(|s| {
        let k = s.spawn(|| fetch(KEV, &kev, false));
        let d = fetch(DEBIAN, &deb, true);
        (
            d,
            k.join().unwrap_or_else(|_| Err(anyhow!("stopped early"))),
        )
    });
    d.map_err(|e| anyhow!("Debian's security tracker: {e:#}"))?;
    k.map_err(|e| anyhow!("CISA's exploited list: {e:#}"))?;
    let kev = parse_kev(&String::from_utf8_lossy(&std::fs::read(&kev)?))
        .ok_or_else(|| anyhow!("CISA's exploited list: it lists nothing"))?;
    let text = unpack(&deb)?;
    // Each package's part is parsed only when an update needs it.
    let all: std::collections::HashMap<String, &serde_json::value::RawValue> =
        serde_json::from_slice(&text).map_err(|e| anyhow!("Debian's security tracker: {e}"))?;
    let mut out = rh_core::security::Checked {
        at: rh_core::now(),
        ..Default::default()
    };
    for (p, _) in pending {
        if rh_core::security::upstream(&p.old) == rh_core::security::upstream(&p.new) {
            continue;
        }
        let dname = debian_name(&p.name, &p.new);
        match all.get(&dname) {
            Some(raw) => {
                let v: serde_json::Value = serde_json::from_str(raw.get())?;
                let sid = sid_version(&v);
                let adv = advisories_for(&dname, &v);
                if sid.is_none() && adv.is_empty() {
                    out.unknown.push(p.name.clone());
                    out.unknown_versions
                        .insert(p.name.clone(), (p.old.clone(), p.new.clone()));
                } else {
                    out.packages
                        .push(assess(&p.name, &p.old, &p.new, &adv, sid.as_deref(), &kev));
                }
            }
            None => {
                out.unknown.push(p.name.clone());
                out.unknown_versions
                    .insert(p.name.clone(), (p.old.clone(), p.new.clone()));
            }
        }
    }
    Ok(out)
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
    let pending: Vec<(Pending, bool)> = c
        .repo
        .iter()
        .map(|p| (p.clone(), false))
        .chain(c.aur.iter().map(|p| (p.clone(), true)))
        .collect();
    let sec_ok = keep(&mut c.security, security(&pending), &mut errors);
    c.errors = errors;
    paths::write_private(&file, &serde_json::to_vec_pretty(&c)?)?;
    println!(
        "{} from the repositories, {} from the AUR, {} config files to merge",
        c.repo.len(),
        c.aur.len(),
        c.merge.len()
    );
    if !sec_ok {
        println!("security fixes not checked");
    } else {
        let sec = &c.security;
        let fixes: usize = sec.packages.iter().map(|f| f.fixes).sum();
        let exploited: Vec<String> = sec
            .packages
            .iter()
            .flat_map(|f| {
                f.exploited
                    .iter()
                    .map(move |e| format!("{} ({})", f.name, e.cve))
            })
            .collect();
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
        if uncertain > 0 {
            extras.push(format!("{uncertain} uncertain backport(s)"));
        }
        let extra = if extras.is_empty() {
            String::new()
        } else {
            format!(", {}", extras.join(", "))
        };
        println!(
            "{fixes} security fixes in {} packages Debian knows, {} with no data{extra}{}",
            sec.packages.iter().filter(|f| f.fixes > 0).count(),
            sec.unknown.len(),
            if exploited.is_empty() {
                ", none known exploited".to_string()
            } else {
                format!("; exploited: {}", exploited.join(", "))
            }
        );
    }
    for e in &c.errors {
        eprintln!("error: {e}");
    }
    Ok(i32::from(!c.errors.is_empty()))
}
