//! Snapper and `limine-snapper-sync` models and pure output parsers.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct SnapEntry {
    pub config: String,
    pub number: u64,
    pub snap_type: String,
    pub pre_number: Option<u64>,
    pub date: String,
    pub cleanup: String,
    pub description: String,
    pub important: bool,
    pub active: bool,
    pub default: bool,
    pub bootable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LimineInfo {
    pub version: String,
    pub last_snapshot: String,
    pub snapshot_entries: Option<u64>,
    pub boot_usage_pct: Option<f32>,
    pub boot_total_text: String,
    pub boot_limit_pct: Option<f32>,
    pub snapshot_files: Option<u64>,
    pub unused_files: Option<u64>,
    pub missing_files: Option<u64>,
    pub corrupted_files: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct SnapDiffItem {
    /// Snapper change code (`+`, `-`, `c`, etc.).
    pub code: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct SnapperReport {
    pub configs: Vec<String>,
    pub entries: Vec<SnapEntry>,
    pub limine: Option<LimineInfo>,
    pub errors: Vec<String>,
}

fn is_important(cleanup: &str, userdata: Option<&Value>) -> bool {
    if cleanup.eq_ignore_ascii_case("important") {
        return true;
    }
    if let Some(obj) = userdata.and_then(Value::as_object) {
        if obj
            .get("important")
            .and_then(Value::as_str)
            .is_some_and(|v| v.eq_ignore_ascii_case("yes") || v.eq_ignore_ascii_case("true"))
        {
            return true;
        }
    }
    false
}

/// Parses `snapper --jsonout -c <config> list` output.
pub fn parse_snapper_list_json(config: &str, json: &str) -> Result<Vec<SnapEntry>, String> {
    let v: Value = serde_json::from_str(json)
        .map_err(|e| format!("invalid snapper JSON for {config}: {e}"))?;
    let arr = v
        .get(config)
        .and_then(Value::as_array)
        .or_else(|| v.as_object().and_then(|o| o.values().next()?.as_array()))
        .ok_or_else(|| format!("snapper JSON missing `{config}` array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(number) = item.get("number").and_then(Value::as_u64) else {
            continue;
        };
        let cleanup = item
            .get("cleanup")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let important = is_important(&cleanup, item.get("userdata"));
        out.push(SnapEntry {
            config: config.to_string(),
            number,
            snap_type: item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("single")
                .to_string(),
            pre_number: item.get("pre-number").and_then(Value::as_u64),
            date: crate::printable(item.get("date").and_then(Value::as_str).unwrap_or("")),
            cleanup,
            description: crate::printable(
                item.get("description")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            ),
            important,
            active: item.get("active").and_then(Value::as_bool).unwrap_or(false),
            default: item
                .get("default")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            bootable: false,
        });
    }
    Ok(out)
}

/// Parses `limine-snapper-list` output into the set of bootable snapshot IDs.
pub fn parse_limine_list(text: &str) -> Vec<u64> {
    let mut ids = Vec::new();
    for line in text.lines() {
        let clean = line.trim();
        if clean.is_empty() {
            continue;
        }
        let first = clean.split(['│', '|']).next().unwrap_or("").trim();
        if let Ok(id) = first.parse::<u64>() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids.sort_unstable();
    ids
}

/// Parses `limine-snapper-info` key/value output.
pub fn parse_limine_info(text: &str) -> LimineInfo {
    let mut info = LimineInfo::default();
    let leading_u64 = |s: &str| -> Option<u64> { s.split_whitespace().next()?.parse::<u64>().ok() };
    for line in text.lines() {
        let line = line.split('\r').next_back().unwrap_or(line).trim();
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = crate::printable(v.trim());
        match key {
            "Version" => info.version = val,
            "Last snapshot" => info.last_snapshot = val,
            "Snapshot entries" => info.snapshot_entries = leading_u64(&val),
            "Boot usage" => {
                // "20.61% of 2.00 GiB (max 85.0%)"
                if let Some((pct, rest)) = val.split_once('%') {
                    info.boot_usage_pct = pct.trim().parse::<f32>().ok();
                    if let Some(after_of) = rest.trim().strip_prefix("of ") {
                        if let Some((sz, max_part)) = after_of.split_once('(') {
                            info.boot_total_text = sz.trim().to_string();
                            if let Some(m) = max_part.strip_prefix("max ") {
                                info.boot_limit_pct = m
                                    .trim_end_matches(')')
                                    .trim_end_matches('%')
                                    .trim()
                                    .parse::<f32>()
                                    .ok();
                            }
                        } else {
                            info.boot_total_text = after_of.trim().to_string();
                        }
                    }
                }
            }
            "Snapshot files" => info.snapshot_files = leading_u64(&val),
            "Unused files" => info.unused_files = leading_u64(&val),
            "Missing files" => info.missing_files = leading_u64(&val),
            "Corrupted files" => info.corrupted_files = leading_u64(&val),
            _ => {}
        }
    }
    info
}

/// Parses `snapper -c <config> status <from>..<to>` lines.
pub fn parse_snapper_status(text: &str) -> Vec<SnapDiffItem> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((code, path)) = trimmed.split_once(' ') else {
            continue;
        };
        let path = path.trim();
        if !path.is_empty() {
            out.push(SnapDiffItem {
                code: crate::printable(code),
                path: crate::printable(path),
            });
        }
    }
    out
}

/// Safety guard preventing pruning of `#0`, active/default, or pinned snapshots.
pub fn can_prune(entry: &SnapEntry) -> Result<(), &'static str> {
    if entry.number == 0 {
        return Err("snapshot #0 is the live current state");
    }
    if entry.active {
        return Err("snapshot is currently active");
    }
    if entry.default {
        return Err("snapshot is the default boot subvolume");
    }
    if entry.important {
        return Err("snapshot is pinned (unpin it first)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_snapper_json_and_protects_pinned_or_live() {
        let sample = r#"{
          "root": [
            {"subvolume":"/","number":0,"default":false,"active":false,"type":"single","pre-number":null,"date":"","cleanup":"","description":"current","userdata":null},
            {"subvolume":"/","number":3463,"default":false,"active":false,"type":"pre","pre-number":null,"date":"2026-12-30 14:06:13","cleanup":"number","description":"pacman -U","userdata":null},
            {"subvolume":"/","number":3464,"default":false,"active":true,"type":"post","pre-number":3463,"date":"2026-12-30 14:06:13","cleanup":"","description":"lamproom","userdata":{"important":"yes"}}
          ]
        }"#;
        let entries = parse_snapper_list_json("root", sample).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(can_prune(&entries[0]).is_err());
        assert!(can_prune(&entries[1]).is_ok());
        assert!(can_prune(&entries[2]).is_err());
        assert!(entries[2].important);
        assert_eq!(entries[2].pre_number, Some(3463));
    }

    #[test]
    fn parses_real_limine_outputs_and_snapper_status() {
        let list = "\
 ID   │ Date                │ Description
──────┼─────────────────────┼──────────────────────────────
 1360 │ 2026-12-01 00:00:00 │ timeline
 3402 │ 2026-12-30 07:12:55 │ pacman -U
 3403 │ 2026-12-30 07:12:56 │ lamproom-points-bin
";
        assert_eq!(parse_limine_list(list), vec![1360, 3402, 3403]);

        let info = "\
Version           : 1.33.3
Last snapshot     : ID: 3464, date: 2026-12-30 14:06:13
Snapshot entries  : 77 (max: auto)
Boot usage        : 20.61% of 2.00 GiB (max 85.0%)
Verifying files ...\rSnapshot files    : 9 (314.7 MiB)
Unused files      : 0
Missing files     : 0
Corrupted files   : 0
";
        let parsed = parse_limine_info(info);
        assert_eq!(parsed.version, "1.33.3");
        assert_eq!(parsed.snapshot_entries, Some(77));
        assert_eq!(parsed.boot_usage_pct, Some(20.61));
        assert_eq!(parsed.boot_total_text, "2.00 GiB");
        assert_eq!(parsed.boot_limit_pct, Some(85.0));
        assert_eq!(parsed.snapshot_files, Some(9));
        assert_eq!(parsed.missing_files, Some(0));

        let status = "\
c..... /var/cache/ldconfig/aux-cache
-..... /var/lib/pacman/local/lamproom-3-1
+..... /var/lib/pacman/local/lamproom-4-1
";
        let diff = parse_snapper_status(status);
        assert_eq!(diff.len(), 3);
        assert_eq!(diff[0].code, "c.....");
        assert_eq!(diff[2].path, "/var/lib/pacman/local/lamproom-4-1");
    }
}
