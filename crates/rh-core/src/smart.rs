//! Drive health (SMART): how `smartctl`'s answer reads, and what
//! `rh smart check` saves. Asking a drive takes root and may wake it, so the
//! daemon never does; `collect::smart` reads the saved answer.

use crate::model::DriveHealth;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

/// Retention window for daily SMART samples.
const HISTORY_KEEP_SECS: f64 = 365.0 * 86_400.0;
/// Minimum elapsed window (seconds) before computing a daily burn rate.
const MIN_RATE_SPAN_SECS: f64 = 3600.0;
/// Window used for 7-day write deltas.
const WEEK_SECS: f64 = 7.0 * 86_400.0;

/// One persisted SMART reading for a drive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct SmartSample {
    pub at: f64,
    /// UTC calendar day (`YYYY-MM-DD`).
    pub day: String,
    pub bytes_written: Option<u64>,
    pub bytes_read: Option<u64>,
    pub data_units_written: Option<u64>,
    pub wear: Option<f32>,
    pub spare: Option<f32>,
    pub temp: Option<f32>,
    pub media_errors: Option<u64>,
    pub hours: Option<u64>,
}

/// Time series of SMART readings for one physical drive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DriveSeries {
    pub id: String,
    pub name: String,
    pub model: Option<String>,
    pub samples: Vec<SmartSample>,
}

/// Multi-day SMART endurance and write-volume history (`smart-history.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct SmartHistory {
    pub drives: Vec<DriveSeries>,
}

/// Converts Unix seconds to a UTC `YYYY-MM-DD` date string (Howard Hinnant civil-from-days).
pub fn day_key(unix_secs: f64) -> String {
    let z = (unix_secs.floor() as i64).div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

impl SmartHistory {
    pub fn load(path: &Path) -> SmartHistory {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::paths::write_private(path, &bytes)
    }

    /// Appends `health` for `id`, coalescing prior days to one latest sample
    /// per day and keeping today's oldest and newest samples up to 365 days.
    pub fn record(&mut self, id: &str, health: &DriveHealth) {
        if id.is_empty() || health.at <= 0.0 {
            return;
        }
        let today = day_key(health.at);
        let sample = SmartSample {
            at: health.at,
            day: today.clone(),
            bytes_written: health.bytes_written,
            bytes_read: health.bytes_read,
            data_units_written: health.data_units_written,
            wear: health.wear,
            spare: health.spare,
            temp: health.temp,
            media_errors: health.media_errors,
            hours: health.hours,
        };
        let pos = self.drives.iter().position(|d| d.id == id);
        let series = match pos {
            Some(i) => &mut self.drives[i],
            None => {
                self.drives.push(DriveSeries {
                    id: id.to_string(),
                    name: health.name.clone(),
                    model: health.model.clone(),
                    samples: vec![],
                });
                self.drives.last_mut().unwrap()
            }
        };
        series.name = health.name.clone();
        if health.model.is_some() {
            series.model = health.model.clone();
        }
        series.samples.push(sample);
        series
            .samples
            .sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
        let cutoff = health.at - HISTORY_KEEP_SECS;
        series.samples.retain(|s| s.at >= cutoff);
        coalesce_samples(&mut series.samples, &today);
    }

    /// Returns `(write_rate_day, write_delta_7d, history_days)` for `id`.
    pub fn stats_for(&self, id: &str, now: f64) -> (Option<f64>, Option<u64>, u32) {
        let Some(series) = self.drives.iter().find(|d| d.id == id) else {
            return (None, None, 0);
        };
        let days: BTreeSet<&str> = series.samples.iter().map(|s| s.day.as_str()).collect();
        let history_days = days.len() as u32;
        let written: Vec<(f64, u64)> = series
            .samples
            .iter()
            .filter_map(|s| Some((s.at, s.bytes_written?)))
            .collect();
        if written.len() < 2 {
            return (None, None, history_days);
        }
        let (last_at, last_bytes) = *written.last().unwrap();
        let window_start = (now.max(last_at)) - WEEK_SECS;
        // Walk forward from the earliest sample inside the 7d window (or one step before if available)
        // ignoring counter resets where last < base.
        let mut base = None;
        for &(at, bytes) in &written {
            if at < window_start {
                continue;
            }
            if last_at - at >= MIN_RATE_SPAN_SECS && last_bytes >= bytes {
                base = Some((at, bytes));
                break;
            }
        }
        let Some((base_at, base_bytes)) = base else {
            return (None, None, history_days);
        };
        let delta = last_bytes.saturating_sub(base_bytes);
        let span_days = (last_at - base_at) / 86_400.0;
        let rate_day = (span_days > 0.0).then_some(delta as f64 / span_days);
        (rate_day, Some(delta), history_days)
    }
}

fn coalesce_samples(samples: &mut Vec<SmartSample>, today: &str) {
    let mut out: Vec<SmartSample> = Vec::with_capacity(samples.len());
    let mut i = 0;
    while i < samples.len() {
        let day = samples[i].day.as_str();
        let mut end = i + 1;
        while end < samples.len() && samples[end].day == day {
            end += 1;
        }
        if day == today && end - i >= 2 {
            out.push(samples[i].clone());
            out.push(samples[end - 1].clone());
        } else {
            out.push(samples[end - 1].clone());
        }
        i = end;
    }
    *samples = out;
}

/// Computes per-day bytes written deltas from a drive's sample list.
/// Counter resets (`cur < prev`) clamp that day's delta to 0.
pub fn daily_deltas(samples: &[SmartSample]) -> Vec<(String, u64)> {
    let mut by_day: Vec<(&str, u64, u64)> = Vec::new();
    for s in samples {
        let Some(bw) = s.bytes_written else {
            continue;
        };
        match by_day.last_mut() {
            Some((d, _lo, hi)) if *d == s.day => {
                *hi = bw;
            }
            _ => by_day.push((s.day.as_str(), bw, bw)),
        }
    }
    if by_day.is_empty() {
        return vec![];
    }
    if by_day.len() == 1 {
        let (d, lo, hi) = by_day[0];
        return if hi > lo {
            vec![(d.to_string(), hi - lo)]
        } else {
            vec![]
        };
    }
    let mut out = Vec::with_capacity(by_day.len().saturating_sub(1));
    for pair in by_day.windows(2) {
        let prev = pair[0].2;
        let (day, _, cur) = pair[1];
        out.push((day.to_string(), cur.saturating_sub(prev)));
    }
    out
}

/// What the last `rh smart check` read (`smart.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Checked {
    pub drives: Vec<Saved>,
}

/// One drive's reading, kept under the drive's own id: `nvme0n1` can be
/// another drive after a reboot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Saved {
    pub id: String,
    pub health: DriveHealth,
}

/// NVMe's critical warning bits. Bit 1, temperature, is left to the
/// temperature rule, which reads it live.
const NVME_WARNINGS: [(u64, &str); 5] = [
    (1 << 0, "its spare blocks ran out"),
    (1 << 2, "too many errors to rely on it"),
    (1 << 3, "it went read-only"),
    (1 << 4, "its write cache backup failed"),
    (1 << 5, "its persistent memory went read-only"),
];

/// Reads `smartctl --json -H -A`. The error is what smartctl said when the
/// answer holds no health at all.
pub fn parse(json: &str) -> Result<DriveHealth, String> {
    let v: Value = serde_json::from_str(json).map_err(|_| "smartctl printed no JSON")?;
    let num = |p: &str| v.pointer(p).and_then(Value::as_f64).map(|n| n as f32);
    let whole = |p: &str| v.pointer(p).and_then(Value::as_u64);
    let nvme = "/nvme_smart_health_information_log";
    let passed = v.pointer("/smart_status/passed").and_then(Value::as_bool);
    let attributes = v
        .pointer("/ata_smart_attributes/table")
        .and_then(Value::as_array);
    if passed.is_none() && v.pointer(nvme).is_none() && attributes.is_none() {
        let said = v
            .pointer("/smartctl/messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|m| m.get("string")?.as_str())
            .next_back();
        return Err(crate::printable(said.unwrap_or("it reports no health")));
    }
    let data_units_written = whole(&format!("{nvme}/data_units_written"));
    let data_units_read = whole(&format!("{nvme}/data_units_read"));
    let mut h = DriveHealth {
        wear: num("/endurance_used/current_percent")
            .or_else(|| num(&format!("{nvme}/percentage_used"))),
        spare: num("/spare_available/current_percent")
            .or_else(|| num(&format!("{nvme}/available_spare"))),
        spare_min: num("/spare_available/threshold_percent")
            .or_else(|| num(&format!("{nvme}/available_spare_threshold"))),
        temp: num("/temperature/current"),
        hours: whole("/power_on_time/hours"),
        media_errors: whole(&format!("{nvme}/media_errors")),
        data_units_written,
        data_units_read,
        bytes_written: data_units_written.map(|u| u.saturating_mul(512_000)),
        bytes_read: data_units_read.map(|u| u.saturating_mul(512_000)),
        ..Default::default()
    };
    if let Some(table) = attributes {
        let raw = |id: u64| {
            table
                .iter()
                .find(|a| a.get("id").and_then(Value::as_u64) == Some(id))
                .and_then(|a| a.pointer("/raw/value")?.as_u64())
        };
        let scaled = |id: u64| {
            let attr = table
                .iter()
                .find(|a| a.get("id").and_then(Value::as_u64) == Some(id))?;
            let val = attr.pointer("/raw/value")?.as_u64()?;
            let name = attr
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let mult = if name.contains("gib") {
                1u64 << 30
            } else if name.contains("32mib") {
                32u64 << 20
            } else {
                512
            };
            Some(val.saturating_mul(mult))
        };
        // Sectors moved for being bad, and ones waiting to be: 197 and 198
        // count much the same sectors, so only the larger counts.
        let (moved, waiting) = (raw(5), raw(197).max(raw(198)));
        if moved.is_some() || waiting.is_some() {
            let sum = moved.unwrap_or(0).saturating_add(waiting.unwrap_or(0));
            h.media_errors = Some(sum);
        }
        if h.bytes_written.is_none() {
            h.bytes_written = scaled(241);
        }
        if h.bytes_read.is_none() {
            h.bytes_read = scaled(242);
        }
    }
    let warning =
        whole(&format!("{nvme}/critical_warning")).or_else(|| whole("/smart_status/nvme/value"));
    match warning {
        Some(bits) => {
            let why: Vec<&str> = NVME_WARNINGS
                .iter()
                .filter(|(bit, _)| bits & bit != 0)
                .map(|(_, w)| *w)
                .collect();
            h.failing = !why.is_empty();
            h.why = why.join(", ");
        }
        None => h.failing = passed == Some(false),
    }
    if !h.failing && matches!((h.spare, h.spare_min), (Some(s), Some(m)) if m > 0.0 && s <= m) {
        h.failing = true;
        h.why = NVME_WARNINGS[0].1.into();
    }
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NVME: &str = include_str!("../testdata/smart-nvme.json");

    #[test]
    fn reads_an_nvme_drive() {
        let h = parse(NVME).unwrap();
        assert_eq!(
            (h.wear, h.spare, h.spare_min),
            (Some(5.0), Some(100.0), Some(5.0))
        );
        assert_eq!((h.media_errors, h.hours), (Some(0), Some(48821)));
        assert_eq!(h.data_units_written, Some(164_844_675));
        assert_eq!(h.data_units_read, Some(118_172_088));
        assert_eq!(h.bytes_written, Some(164_844_675 * 512_000));
        assert_eq!(h.bytes_read, Some(118_172_088 * 512_000));
        assert!(!h.failing);

        let with = |bits: u64| {
            let new = format!("\"critical_warning\": {bits}");
            let t = NVME.replace("\"critical_warning\": 0", &new);
            assert_ne!(t, NVME);
            parse(&t.replace("\"passed\": true", "\"passed\": false")).unwrap()
        };
        let h = with(0b1001);
        assert!(h.failing);
        assert_eq!(h.why, "its spare blocks ran out, it went read-only");
        // Only hot when it was read: gone by now, and the temperature rule's.
        assert!(!with(0b10).failing);
    }

    #[test]
    fn reads_a_sata_drive() {
        // The parts of smartctl 7.5's ATA schema that are read.
        let ata = |passed: bool, moved: u64, pending: u64| {
            format!(
                r#"{{"smart_status":{{"passed":{passed}}},
                "ata_smart_attributes":{{"revision":16,"table":[
                {{"id":5,"name":"Reallocated_Sector_Ct","value":100,"thresh":10,"raw":{{"value":{moved},"string":"{moved}"}}}},
                {{"id":197,"name":"Current_Pending_Sector","value":100,"thresh":0,"raw":{{"value":{pending},"string":"{pending}"}}}},
                {{"id":198,"name":"Offline_Uncorrectable","value":100,"thresh":0,"raw":{{"value":{pending},"string":"{pending}"}}}}]}},
                "power_on_time":{{"hours":31000}},"temperature":{{"current":38}}}}"#
            )
        };
        let h = parse(&ata(true, 0, 0)).unwrap();
        assert_eq!((h.media_errors, h.failing), (Some(0), false));
        assert_eq!((h.hours, h.temp, h.wear), (Some(31000), Some(38.0), None));
        assert_eq!(parse(&ata(true, 8, 2)).unwrap().media_errors, Some(10));
        assert!(parse(&ata(false, 0, 0)).unwrap().failing);
    }

    #[test]
    fn no_permission_is_not_a_reading() {
        let e = parse(include_str!("../testdata/smart-denied.json")).unwrap_err();
        assert!(e.contains("Permission denied"), "{e}");
        assert!(parse("").is_err());
    }

    #[test]
    fn smart_history_coalesces_days_computes_rate_and_handles_resets() {
        let mut hist = SmartHistory::default();
        let day0 = 1_798_588_800.0; // 2026-12-30 00:00:00 UTC
        assert_eq!(day_key(day0), "2026-12-30");
        let mk = |at: f64, bw: u64| DriveHealth {
            name: "nvme0n1".into(),
            at,
            bytes_written: Some(bw),
            ..Default::default()
        };
        // Prior day: 3 samples coalesce to latest.
        hist.record("eui.1", &mk(day0 - 86_400.0 + 100.0, 1000));
        hist.record("eui.1", &mk(day0 - 86_400.0 + 200.0, 2000));
        hist.record("eui.1", &mk(day0 - 86_400.0 + 300.0, 3000));
        // Today: 3 samples keep oldest and newest.
        hist.record("eui.1", &mk(day0 + 3600.0, 5000));
        hist.record("eui.1", &mk(day0 + 7200.0, 6000));
        hist.record("eui.1", &mk(day0 + 10800.0, 10_000));

        let s = &hist.drives[0].samples;
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].bytes_written, Some(3000));
        assert_eq!(s[1].bytes_written, Some(5000));
        assert_eq!(s[2].bytes_written, Some(10_000));
        let (rate, delta, days) = hist.stats_for("eui.1", day0 + 10800.0);
        assert_eq!(days, 2);
        assert_eq!(delta, Some(7000));
        assert!(rate.is_some_and(|r| r > 6000.0 && r < 6300.0), "{rate:?}");

        let deltas = daily_deltas(s);
        assert_eq!(deltas, vec![("2026-12-30".to_string(), 7000)]);

        // Counter reset clamps daily delta to 0 and skips negative rate.
        hist.record("eui.1", &mk(day0 + 86_400.0 + 100.0, 500));
        assert_eq!(
            daily_deltas(&hist.drives[0].samples).last(),
            Some(&("2026-12-31".to_string(), 0))
        );
        // Pruning past 365 days.
        hist.record("eui.1", &mk(day0 + 400.0 * 86_400.0, 9000));
        assert_eq!(hist.drives[0].samples.len(), 1);
    }

    #[test]
    fn reads_sata_write_counters() {
        let ata = r#"{"smart_status":{"passed":true},
            "ata_smart_attributes":{"table":[
                {"id":241,"name":"Total_LBAs_Written","raw":{"value":2000}},
                {"id":242,"name":"Total_LBAs_Read","raw":{"value":1000}}
            ]}}"#;
        let h = parse(ata).unwrap();
        assert_eq!(h.bytes_written, Some(2000 * 512));
        assert_eq!(h.bytes_read, Some(1000 * 512));

        let gib = r#"{"smart_status":{"passed":true},
            "ata_smart_attributes":{"table":[
                {"id":241,"name":"Host_Writes_GiB","raw":{"value":42}}
            ]}}"#;
        assert_eq!(parse(gib).unwrap().bytes_written, Some(42 << 30));
    }
}
