//! `rh snapshots`: Snapper and `limine-snapper-sync` inspection and actions.

use anyhow::{anyhow, Result};
use rh_core::background::output_within;
use rh_core::snapper::{
    can_prune, parse_limine_info, parse_limine_list, parse_snapper_list_json, parse_snapper_status,
    LimineInfo, SnapEntry, SnapperReport,
};
use std::process::{Command, Output};
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(20);

fn valid_config_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn run_cmd(prog: &str, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(prog);
    cmd.args(args).env("LC_ALL", "C");
    output_within(&mut cmd, DEADLINE).map_err(|e| anyhow!("{prog} did not answer: {e}"))
}

fn needs_sudo(out: &Output) -> bool {
    let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    let stdout = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
    err.contains("permission")
        || err.contains("no permissions")
        || err.contains("not permitted")
        || err.contains("access denied")
        || stdout.contains("no permissions")
}

/// Runs `snapper` as the current user first, falling back to `sudo -n snapper`
/// on permission errors.
fn run_snapper(args: &[&str]) -> Result<Output> {
    let out = run_cmd("snapper", args)?;
    if out.status.success() || !needs_sudo(&out) {
        return Ok(out);
    }
    let mut sargs = Vec::with_capacity(args.len() + 2);
    sargs.push("-n");
    sargs.push("snapper");
    sargs.extend_from_slice(args);
    run_cmd("sudo", &sargs)
}

fn err_line(prog: &str, out: &Output) -> anyhow::Error {
    let err = String::from_utf8_lossy(&out.stderr);
    let line = err
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| rh_core::printable(l.trim()))
        .unwrap_or_else(|| out.status.to_string());
    anyhow!("{prog} failed: {line}")
}

fn list_configs() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir("/etc/snapper/configs")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| valid_config_name(n) && !n.ends_with('~'))
        .collect();
    names.sort();
    names
}

fn limine_info() -> Option<LimineInfo> {
    let out = run_cmd("limine-snapper-info", &[]).ok()?;
    if !out.status.success() {
        return None;
    }
    let info = parse_limine_info(&String::from_utf8_lossy(&out.stdout));
    (!info.version.is_empty() || info.boot_usage_pct.is_some()).then_some(info)
}

fn limine_ids() -> Vec<u64> {
    run_cmd("limine-snapper-list", &[])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_limine_list(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

fn load_config_entries(config: &str) -> Result<Vec<SnapEntry>> {
    if !valid_config_name(config) {
        return Err(anyhow!("invalid snapper config name `{config}`"));
    }
    let out = run_snapper(&["--jsonout", "-c", config, "list"])?;
    if !out.status.success() {
        return Err(err_line("snapper", &out));
    }
    parse_snapper_list_json(config, &String::from_utf8_lossy(&out.stdout)).map_err(|e| anyhow!(e))
}

pub fn run(args: &[String]) -> Result<i32> {
    let json = crate::cli::flag(args, "--json");
    let config_opt = crate::cli::value(args, "--config");
    let mut pos: Vec<&str> = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a == "--config" {
            skip = true;
            continue;
        }
        if a.starts_with('-') {
            continue;
        }
        pos.push(a.as_str());
    }
    match pos.first().copied().unwrap_or("list") {
        "list" => list(config_opt.as_deref(), json),
        "diff" => {
            if pos.len() < 4 {
                return Err(anyhow!(
                    "usage: rh snapshots diff <config> <from> <to> [--json]"
                ));
            }
            diff(pos[1], pos[2], pos[3], json)
        }
        "pin" => {
            if pos.len() < 3 {
                return Err(anyhow!("usage: rh snapshots pin <config> <number>"));
            }
            pin(pos[1], pos[2], true)
        }
        "unpin" => {
            if pos.len() < 3 {
                return Err(anyhow!("usage: rh snapshots unpin <config> <number>"));
            }
            pin(pos[1], pos[2], false)
        }
        "prune" => {
            if pos.len() < 3 {
                return Err(anyhow!("usage: rh snapshots prune <config> <number>..."));
            }
            prune(pos[1], &pos[2..])
        }
        "create" => {
            if pos.len() < 3 {
                return Err(anyhow!("usage: rh snapshots create <config> <description>"));
            }
            create(pos[1], &pos[2..].join(" "))
        }
        other => Err(anyhow!(
            "unknown snapshots subcommand `{other}` (try list, diff, pin, unpin, prune, create)"
        )),
    }
}

fn list(config_opt: Option<&str>, json: bool) -> Result<i32> {
    let configs = match config_opt {
        Some(c) => {
            if !valid_config_name(c) {
                return Err(anyhow!("invalid snapper config name `{c}`"));
            }
            vec![c.to_string()]
        }
        None => list_configs(),
    };
    let bootable = limine_ids();
    let limine = limine_info();
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    for c in &configs {
        match load_config_entries(c) {
            Ok(mut list) => {
                if c == "root" {
                    for e in &mut list {
                        e.bootable = bootable.contains(&e.number);
                    }
                }
                entries.extend(list);
            }
            Err(e) => errors.push(format!("{c}: {e:#}")),
        }
    }
    let report = SnapperReport {
        configs,
        entries,
        limine,
        errors,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(i32::from(
            !report.errors.is_empty() && report.entries.is_empty(),
        ));
    }
    if let Some(lim) = &report.limine {
        println!(
            "Limine Sync {}: entries={}, boot={} ({})",
            if lim.version.is_empty() {
                "unknown"
            } else {
                &lim.version
            },
            lim.snapshot_entries
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".into()),
            lim.boot_usage_pct
                .map(|p| format!("{p:.1}%"))
                .unwrap_or_else(|| "?".into()),
            lim.boot_total_text
        );
    }
    if report.entries.is_empty() {
        println!("No snapshots found.");
    }
    for e in &report.entries {
        let mut flags = Vec::new();
        if e.active {
            flags.push("active");
        }
        if e.default {
            flags.push("default");
        }
        if e.bootable {
            flags.push("bootable");
        }
        if e.important {
            flags.push("pinned");
        }
        let flag_str = if flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", flags.join(","))
        };
        println!(
            "{:<6} #{:<5} {:<6} {:<19} {}{}",
            e.config, e.number, e.snap_type, e.date, e.description, flag_str
        );
    }
    for err in &report.errors {
        eprintln!("error: {}", rh_core::printable(err));
    }
    Ok(i32::from(
        !report.errors.is_empty() && report.entries.is_empty(),
    ))
}

fn diff(config: &str, from: &str, to: &str, json: bool) -> Result<i32> {
    if !valid_config_name(config) {
        return Err(anyhow!("invalid snapper config name `{config}`"));
    }
    let from_n: u64 = from
        .parse()
        .map_err(|_| anyhow!("invalid snapshot number `{from}`"))?;
    let to_n: u64 = to
        .parse()
        .map_err(|_| anyhow!("invalid snapshot number `{to}`"))?;
    let range = format!("{from_n}..{to_n}");
    let out = run_snapper(&["-c", config, "status", &range])?;
    if !out.status.success() {
        return Err(err_line("snapper", &out));
    }
    let items = parse_snapper_status(&String::from_utf8_lossy(&out.stdout));
    if json {
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(0);
    }
    if items.is_empty() {
        println!("No changes between {config} #{from_n} and #{to_n}.");
        return Ok(0);
    }
    for it in &items {
        println!("{} {}", it.code, it.path);
    }
    Ok(0)
}

fn pin(config: &str, num_s: &str, on: bool) -> Result<i32> {
    if !valid_config_name(config) {
        return Err(anyhow!("invalid snapper config name `{config}`"));
    }
    let num: u64 = num_s
        .parse()
        .map_err(|_| anyhow!("invalid snapshot number `{num_s}`"))?;
    let num_str = num.to_string();
    let args = if on {
        [
            "-c",
            config,
            "modify",
            "-c",
            "",
            "-u",
            "important=yes",
            &num_str,
        ]
    } else {
        [
            "-c",
            config,
            "modify",
            "-c",
            "number",
            "-u",
            "important=no",
            &num_str,
        ]
    };
    let out = run_snapper(&args)?;
    if !out.status.success() {
        return Err(err_line("snapper", &out));
    }
    println!(
        "{} snapshot #{num} {}.",
        config,
        if on { "pinned" } else { "unpinned" }
    );
    Ok(0)
}

fn prune(config: &str, nums: &[&str]) -> Result<i32> {
    if !valid_config_name(config) {
        return Err(anyhow!("invalid snapper config name `{config}`"));
    }
    let parsed: Vec<u64> = nums
        .iter()
        .map(|s| {
            s.parse::<u64>()
                .map_err(|_| anyhow!("invalid snapshot number `{s}`"))
        })
        .collect::<Result<_>>()?;
    let entries = load_config_entries(config)?;
    let mut allowed = Vec::with_capacity(parsed.len());
    for n in parsed {
        let Some(entry) = entries.iter().find(|e| e.number == n) else {
            return Err(anyhow!("{config} snapshot #{n} not found"));
        };
        if let Err(reason) = can_prune(entry) {
            return Err(anyhow!("refusing to prune {config} #{n}: {reason}"));
        }
        allowed.push(n.to_string());
    }
    let mut args = vec!["-c", config, "delete"];
    for s in &allowed {
        args.push(s.as_str());
    }
    let out = run_snapper(&args)?;
    if !out.status.success() {
        return Err(err_line("snapper", &out));
    }
    println!("Pruned {config} snapshot(s): {}", allowed.join(", "));
    Ok(0)
}

fn create(config: &str, desc: &str) -> Result<i32> {
    if !valid_config_name(config) {
        return Err(anyhow!("invalid snapper config name `{config}`"));
    }
    let desc = rh_core::printable(desc.trim());
    if desc.is_empty() {
        return Err(anyhow!("snapshot description cannot be empty"));
    }
    let out = run_snapper(&[
        "-c",
        config,
        "create",
        "--type",
        "single",
        "--cleanup-algorithm",
        "number",
        "--description",
        &desc,
        "--print-number",
    ])?;
    if !out.status.success() {
        return Err(err_line("snapper", &out));
    }
    let num = String::from_utf8_lossy(&out.stdout).trim().to_string();
    println!("Created {config} snapshot #{num}: {desc}");
    Ok(0)
}
