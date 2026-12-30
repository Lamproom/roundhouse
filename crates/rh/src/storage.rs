//! `rh storage [scan|growth] [--json]`: directory growth scan and I/O writers.

use anyhow::{anyhow, Result};
use rh_core::collect::space::scan_growth;
use rh_core::config::Config;
use rh_core::storage_growth::GrowthHistory;
use rh_core::{human, paths};
use std::time::Duration;

const PER_ROOT_BUDGET: Duration = Duration::from_secs(12);

/// Updates `storage-growth.json` silently (called from `rh updates check`).
pub fn scan_quiet() {
    let cfg = Config::load().0;
    let scanned = scan_growth(&cfg.storage.watch_growth, PER_ROOT_BUDGET);
    if scanned.is_empty() {
        return;
    }
    let file = paths::storage_growth_file();
    let mut hist = GrowthHistory::load(&file);
    hist.record_scan(scanned, rh_core::now());
    let _ = hist.save(&file);
}

fn format_delta(d: Option<i64>) -> String {
    match d {
        Some(v) if v > 0 => format!("+{}", human(v as u64)),
        Some(v) if v < 0 => format!("-{}", human(v.unsigned_abs())),
        Some(_) => "0 B".into(),
        None => "-".into(),
    }
}

pub fn run(args: &[String]) -> Result<i32> {
    let json = crate::cli::flag(args, "--json");
    let sub = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str)
        .unwrap_or("growth");
    match sub {
        "scan" => scan(json),
        "growth" => growth(json),
        other => Err(anyhow!(
            "`rh storage` does not take `{other}` (try `scan` or `growth`)"
        )),
    }
}

fn scan(json: bool) -> Result<i32> {
    let cfg = Config::load().0;
    let scanned = scan_growth(&cfg.storage.watch_growth, PER_ROOT_BUDGET);
    let file = paths::storage_growth_file();
    let mut hist = GrowthHistory::load(&file);
    hist.record_scan(scanned, rh_core::now());
    hist.save(&file)?;
    let snap = hist.to_snapshot();
    if json {
        println!("{}", serde_json::to_string_pretty(&snap)?);
        return Ok(0);
    }
    if snap.dirs.is_empty() {
        println!("No watched directories found.");
        return Ok(0);
    }
    for d in &snap.dirs {
        let plus = if d.partial { "+" } else { "" };
        println!(
            "{:<26} {:>9}  24h {:>10}  7d {:>10}",
            rh_core::printable(&d.label),
            format!("{}{plus}", human(d.bytes)),
            format_delta(d.delta_24h),
            format_delta(d.delta_7d),
        );
    }
    Ok(0)
}

fn growth(json: bool) -> Result<i32> {
    let hist = GrowthHistory::load(&paths::storage_growth_file());
    let growth = hist.to_snapshot();
    let (snap, _) = crate::cli::snapshot_for_cmd(true);
    if json {
        let out = serde_json::json!({
            "storage_growth": growth,
            "io_apps": snap.io_apps,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(0);
    }
    if growth.dirs.is_empty() {
        println!("No directory growth history yet. Run `rh storage scan`.");
    } else {
        println!("Directory growth:");
        for d in &growth.dirs {
            let plus = if d.partial { "+" } else { "" };
            println!(
                "  {:<26} {:>9}  24h {:>10}  7d {:>10}",
                rh_core::printable(&d.label),
                format!("{}{plus}", human(d.bytes)),
                format_delta(d.delta_24h),
                format_delta(d.delta_7d),
            );
        }
    }
    if !snap.io_apps.is_empty() {
        println!("\nTop I/O writers:");
        for a in snap.io_apps.iter().take(12) {
            let src = if a.from_cgroup { "cgroup" } else { "proc" };
            println!(
                "  {:<28} 24h {:>8}  7d {:>8}  now {:>8}/s  [{src}]",
                rh_core::truncate_chars(&rh_core::printable(&a.name), 28),
                human(a.written_24h),
                human(a.written_7d),
                human(a.write_bps.max(0.0) as u64),
            );
        }
    }
    Ok(0)
}
