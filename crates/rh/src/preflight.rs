//! `rh preflight`: evaluates maintenance readiness before an upgrade or reboot.

use anyhow::Result;
use rh_core::background::output_within;
use rh_core::preflight::{evaluate_preflight, CheckStatus};
use serde_json::Value;
use std::process::Command;
use std::time::Duration;

fn session_preflight() -> Option<Value> {
    let mut cmd = Command::new("lamproom");
    cmd.args(["session", "preflight", "--action", "reboot", "--json"]);
    let out = output_within(&mut cmd, Duration::from_secs(2)).ok()?;
    if out.stdout.is_empty() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

pub fn run(json: bool) -> Result<i32> {
    let (snap, _) = crate::cli::snapshot_for_cmd(true);
    let session = session_preflight();
    let report = evaluate_preflight(&snap, session.as_ref(), rh_core::now());
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(if report.ready { 0 } else { 2 });
    }
    let verdict = if report.ready { "READY" } else { "BLOCKED" };
    println!(
        "Preflight: {verdict} ({} blocker(s), {} warning(s))",
        report.blockers, report.warnings
    );
    for c in &report.checks {
        let tag = match c.status {
            CheckStatus::Pass => "PASS",
            CheckStatus::Warn => "WARN",
            CheckStatus::Block => "BLOCK",
            CheckStatus::Unknown => "INFO",
        };
        println!(
            "  [{tag:<5}] {:<20} {}",
            rh_core::printable(&c.label),
            rh_core::printable(&c.detail)
        );
    }
    Ok(if report.ready { 0 } else { 2 })
}
