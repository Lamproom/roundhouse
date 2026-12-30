//! `rh smart check`: asks smartctl what each drive says about its own
//! health, and saves the answers for the daemon to read. It runs programs
//! that need root on most machines, so the daemon never does it.

use anyhow::{anyhow, Result};
use rh_core::background::output_within;
use rh_core::collect::smart::drives;
use rh_core::config::Config;
use rh_core::model::DriveHealth;
use rh_core::paths;
use rh_core::smart::{parse, Checked, Saved};
use std::process::{Command, Output};
use std::time::Duration;

/// A drive that is failing can take this long to answer, or never do it.
const DEADLINE: Duration = Duration::from_secs(30);

fn run(c: &mut Command) -> Result<Output> {
    let name = c.get_program().to_string_lossy().into_owned();
    output_within(c, DEADLINE).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound if name == "smartctl" => {
            anyhow!("smartctl is not installed (it is in smartmontools)")
        }
        std::io::ErrorKind::NotFound => anyhow!("{name} is not installed"),
        _ => anyhow!("smartctl did not answer: {e}"),
    })
}

/// Its exit code has a bit for each thing wrong with the drive, so a reading
/// can come with any of them.
fn reading(out: &Output) -> Result<DriveHealth> {
    parse(&String::from_utf8_lossy(&out.stdout)).map_err(|e| anyhow!(e))
}

/// One drive's health. Tries as this user first; `sudo` allows a second try
/// as root when that was not enough, and never asks for a password.
fn ask(name: &str, sudo: bool) -> Result<DriveHealth> {
    let dev = format!("/dev/{name}");
    // A disk that spun down stays asleep.
    let args = ["--json", "-H", "-A", "-n", "standby", dev.as_str()];
    let denied = |e: &anyhow::Error| {
        let e = e.to_string();
        // Opening the device, or asking an open one.
        e.contains("Permission denied") || e.contains("Operation not permitted")
    };
    match reading(&run(Command::new("smartctl").args(args))?) {
        Err(e) if denied(&e) && !sudo => Err(anyhow!(
            "only root may read it; `smart_sudo` under [health] in the config lets this use sudo"
        )),
        Err(e) if denied(&e) => {
            let out = run(Command::new("sudo").args(["-n", "smartctl"]).args(args))?;
            // smartctl always prints JSON, so without any it was sudo that
            // said no.
            if out.stdout.is_empty() {
                let said = String::from_utf8_lossy(&out.stderr);
                let said = said.lines().next_back().unwrap_or("it gave no reason");
                return Err(anyhow!("sudo did not run smartctl: {said}"));
            }
            reading(&out)
        }
        r => r,
    }
}

/// Reads every drive and saves what answered. A drive that did not answer
/// keeps its last reading. Returns the new readings and what went wrong.
pub fn refresh(sudo: bool) -> Result<(Vec<DriveHealth>, Vec<String>)> {
    let file = paths::smart_file();
    let old: Checked = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let (mut all, mut fresh, mut errors) = (Checked::default(), vec![], vec![]);
    for d in drives("/sys".as_ref()) {
        match ask(&d.name, sudo) {
            Ok(mut health) => {
                health.at = rh_core::now();
                (health.name, health.model) = (d.name, d.model);
                fresh.push(health.clone());
                all.drives.push(Saved { id: d.id, health });
            }
            Err(e) => {
                errors.push(format!("{}: {e:#}", d.name));
                all.drives
                    .extend(old.drives.iter().find(|s| s.id == d.id).cloned());
            }
        }
    }
    if !fresh.is_empty() {
        paths::write_private(&file, &serde_json::to_vec_pretty(&all)?)?;
    }
    Ok((fresh, errors))
}

pub fn check() -> Result<i32> {
    let (fresh, errors) = refresh(Config::load().0.health.smart_sudo)?;
    for h in &fresh {
        let model = h.model.as_deref().unwrap_or("unknown model");
        println!(
            "{} ({}): {}",
            h.name,
            rh_core::printable(model),
            h.sentence()
        );
    }
    for e in &errors {
        eprintln!("error: {}", rh_core::printable(e));
    }
    if fresh.is_empty() && errors.is_empty() {
        return Err(anyhow!("no NVMe or SATA drives found"));
    }
    Ok(i32::from(!errors.is_empty()))
}
