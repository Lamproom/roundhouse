//! `rh updates check`: asks the repositories, the AUR and Arch news what is
//! new, and saves the answer for the daemon to read. It runs programs and
//! uses the network, so a timer runs it and the daemon never does. It
//! installs nothing.

use anyhow::{anyhow, Result};
use rh_core::background::output_within;
use rh_core::model::Firmware;
use rh_core::paths;
use rh_core::updates::{parse_firmware, parse_news, parse_pending, Checked, Pending};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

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

/// Firmware fwupd has a newer release for; nothing on a machine without
/// fwupd. Its own timer fetches the release list.
fn firmware() -> Result<Vec<Firmware>> {
    let mut c = Command::new("fwupdmgr");
    c.args(["get-updates", "--no-authenticate", "--json"]);
    let out = match output_within(&mut c, Duration::from_secs(60)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        r => r.map_err(|e| anyhow!("fwupdmgr did not answer: {e}"))?,
    };
    match parse_firmware(&String::from_utf8_lossy(&out.stdout)) {
        Some(f) => Ok(f),
        // Its exit code for "nothing to do".
        None if out.status.code() == Some(2) => Ok(vec![]),
        None => Err(failure("fwupdmgr", &out)),
    }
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

/// Orphan packages installed only as dependencies no longer required.
fn orphans() -> Result<Vec<String>> {
    let out = run("pacman", &["-Qdtq"])?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| rh_core::printable(l.trim()))
            .filter(|l| !l.is_empty())
            .collect()),
        // pacman -Qdtq exits 1 with empty stdout when there are no orphans.
        Some(1) if out.stdout.is_empty() && out.stderr.is_empty() => Ok(vec![]),
        _ => Err(failure("pacman", &out)),
    }
}

/// Downloads `url` to `path` unless the copy there is current. Returns `true`
/// when a fresh copy was downloaded (HTTP 200).
fn fetch(url: &str, path: &std::path::Path, gzip: bool) -> Result<bool> {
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
    let updated = String::from_utf8_lossy(&out.stdout).trim() == "200";
    if updated {
        std::fs::rename(&part, path)?;
    }
    let _ = std::fs::remove_file(&part);
    Ok(updated)
}

fn file_sig(path: &std::path::Path) -> Option<(u64, u64)> {
    let m = std::fs::metadata(path).ok()?;
    let secs = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((secs, m.len()))
}

struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    free_tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.cur.len() {
            let old = std::mem::take(&mut self.cur);
            if old.capacity() > 0 {
                let _ = self.free_tx.try_send(old);
            }
            match self.rx.recv() {
                Ok(chunk) => {
                    self.cur = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = (self.cur.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Streams Debian's security tracker JSON (decompressing in-process with
/// `flate2::read::MultiGzDecoder` on a helper thread when gzipped) and extracts
/// only `wanted`.
fn extract_debian_from_file(
    path: &std::path::Path,
    wanted: &std::collections::HashSet<&str>,
) -> Result<rh_core::security::DebianPackages> {
    use std::io::{BufReader, Read, Seek, SeekFrom};
    if wanted.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut file = std::fs::File::open(path)?;
    let mut magic = [0u8; 2];
    let n = file.read(&mut magic)?;
    let is_gz = n == 2 && magic == [0x1f, 0x8b];
    file.seek(SeekFrom::Start(0))?;
    if !is_gz {
        let reader = BufReader::with_capacity(256 * 1024, file);
        return rh_core::security::extract_debian_packages(reader, wanted)
            .map_err(|e| anyhow!("Debian's security tracker: {e}"));
    }
    let (data_tx, data_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
    let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(6);
    for _ in 0..5 {
        let _ = free_tx.try_send(vec![0u8; 256 * 1024]);
    }
    let (parsed, gunzip_res) = std::thread::scope(|s| {
        let dec = s.spawn(move || -> std::io::Result<()> {
            let mut gz =
                flate2::read::MultiGzDecoder::new(BufReader::with_capacity(256 * 1024, file));
            loop {
                let mut buf = free_rx.try_recv().unwrap_or_else(|_| vec![0u8; 256 * 1024]);
                buf.resize(256 * 1024, 0);
                let mut filled = 0usize;
                while filled < buf.len() {
                    match gz.read(&mut buf[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                if filled == 0 {
                    break;
                }
                buf.truncate(filled);
                if data_tx.send(buf).is_err() {
                    // Drain remainder so the gzip CRC/ISIZE trailer is still verified.
                    let _ = std::io::copy(&mut gz, &mut std::io::sink())?;
                    break;
                }
            }
            Ok(())
        });
        let reader = ChannelReader {
            rx: data_rx,
            free_tx,
            cur: Vec::new(),
            pos: 0,
        };
        let parsed = rh_core::security::extract_debian_packages(reader, wanted);
        let gunzip_res = dec
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("gzip thread panicked")));
        (parsed, gunzip_res)
    });
    gunzip_res.map_err(|e| anyhow!("Debian's security tracker gzip stream: {e}"))?;
    parsed.map_err(|e| anyhow!("Debian's security tracker: {e}"))
}

/// What each pending update that changes version fixes, by Debian's
/// tracker, and which of those bugs CISA lists as exploited.
fn security(
    repo: &[Pending],
    aur: &[Pending],
    prev: &rh_core::security::Checked,
    deb_path: &std::path::Path,
    kev_path: &std::path::Path,
    deb_changed: bool,
    kev_changed: bool,
) -> Result<rh_core::security::Checked> {
    use rh_core::security::{assess, debian_name_cow, parse_kev, upstream_cow};
    let deb_sig = file_sig(deb_path);
    let kev_sig = file_sig(kev_path);
    let ver = env!("CARGO_PKG_VERSION");
    let mut out = rh_core::security::Checked {
        at: rh_core::now(),
        deb_sig,
        kev_sig,
        assessed_by: Some(ver.to_string()),
        ..Default::default()
    };
    let can_reuse = !deb_changed
        && !kev_changed
        && prev.at > 0.0
        && prev.deb_sig.is_some()
        && prev.deb_sig == deb_sig
        && prev.kev_sig.is_some()
        && prev.kev_sig == kev_sig
        && prev.assessed_by.as_deref() == Some(ver);
    let prev_pkgs: std::collections::HashMap<&str, &rh_core::security::Fixes> = if can_reuse {
        prev.packages.iter().map(|f| (f.name.as_str(), f)).collect()
    } else {
        std::collections::HashMap::new()
    };
    let mut need: Vec<(&Pending, std::borrow::Cow<'_, str>)> = Vec::new();
    let mut wanted: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for p in repo.iter().chain(aur.iter()) {
        if upstream_cow(&p.old) == upstream_cow(&p.new) {
            continue;
        }
        if can_reuse {
            if let Some(f) = prev_pkgs.get(p.name.as_str()) {
                if f.old == p.old && f.new == p.new {
                    out.packages.push((*f).clone());
                    continue;
                }
            }
            if let Some((po, pn)) = prev.unknown_versions.get(&p.name) {
                if po == &p.old && pn == &p.new {
                    out.unknown.push(p.name.clone());
                    out.unknown_versions
                        .insert(p.name.clone(), (p.old.clone(), p.new.clone()));
                    continue;
                }
            }
        }
        need.push((p, debian_name_cow(&p.name, &p.new)));
    }
    if need.is_empty() {
        return Ok(out);
    }
    for (_, dname) in &need {
        wanted.insert(dname.as_ref());
    }
    let kev_bytes = std::fs::read(kev_path)?;
    let kev_text = String::from_utf8_lossy(&kev_bytes);
    let kev =
        parse_kev(&kev_text).ok_or_else(|| anyhow!("CISA's exploited list: it lists nothing"))?;
    let all = extract_debian_from_file(deb_path, &wanted)?;
    for (p, dname) in &need {
        match all.get(dname.as_ref()) {
            Some((sid, adv)) if sid.is_some() || !adv.is_empty() => {
                out.packages
                    .push(assess(&p.name, &p.old, &p.new, adv, sid.as_deref(), &kev));
            }
            _ => {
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
    let dir = paths::cache_dir();
    let (deb, kev) = (dir.join("debian-security.json.gz"), dir.join("kev.json"));
    let smart_sudo = rh_core::config::Config::load().0.health.smart_sudo;
    let (r, a, n, d, k, f, m, o) = std::thread::scope(|s| {
        let r = s.spawn(repo);
        let a = s.spawn(aur);
        let n = s.spawn(news);
        let d = s.spawn(|| fetch(DEBIAN, &deb, true));
        let k = s.spawn(|| fetch(KEV, &kev, false));
        let f = s.spawn(firmware);
        let o = s.spawn(orphans);
        // Drives that only root may read are no failure of this check; the
        // drawer says how old the last reading is.
        let smart = s.spawn(move || crate::smart::refresh(smart_sudo));
        let growth = s.spawn(crate::storage::scan_quiet);
        let m = merge();
        fn gone<T>() -> Result<T> {
            Err(anyhow!("a check stopped early"))
        }
        let _ = smart.join();
        let _ = growth.join();
        (
            r.join().unwrap_or_else(|_| gone()),
            a.join().unwrap_or_else(|_| gone()),
            n.join().unwrap_or_else(|_| gone()),
            d.join().unwrap_or_else(|_| gone()),
            k.join().unwrap_or_else(|_| gone()),
            f.join().unwrap_or_else(|_| gone()),
            m,
            o.join().unwrap_or_else(|_| gone()),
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
    if let Ok(o) = o {
        c.orphans = o;
    }
    // Not every machine lets fwupd answer, so this fails nothing: the last
    // answer stands.
    match f {
        Ok(f) => c.firmware = f,
        Err(e) => println!(
            "firmware not checked: {}",
            rh_core::printable(&format!("{e:#}"))
        ),
    }
    let sec_res = match (d, k) {
        (Ok(deb_changed), Ok(kev_changed)) => security(
            &c.repo,
            &c.aur,
            &c.security,
            &deb,
            &kev,
            deb_changed,
            kev_changed,
        ),
        (Err(e), _) => Err(anyhow!("Debian's security tracker: {e:#}")),
        (_, Err(e)) => Err(anyhow!("CISA's exploited list: {e:#}")),
    };
    let sec_ok = keep(&mut c.security, sec_res, &mut errors);
    c.errors = errors;
    paths::write_private(&file, &serde_json::to_vec_pretty(&c)?)?;
    println!(
        "{} from the repositories, {} from the AUR, {} config files to merge, {} firmware, {} orphans",
        c.repo.len(),
        c.aur.len(),
        c.merge.len(),
        c.firmware.len(),
        c.orphans.len()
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
