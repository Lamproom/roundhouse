//! Drive health (SMART): how `smartctl`'s answer reads, and what
//! `rh smart check` saves. Asking a drive takes root and may wake it, so the
//! daemon never does; `collect::smart` reads the saved answer.

use crate::model::DriveHealth;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
        ..Default::default()
    };
    if let Some(table) = attributes {
        let raw = |id: u64| {
            table
                .iter()
                .find(|a| a.get("id").and_then(Value::as_u64) == Some(id))
                .and_then(|a| a.pointer("/raw/value")?.as_u64())
        };
        // Sectors moved for being bad, and ones waiting to be: 197 and 198
        // count much the same sectors, so only the larger counts.
        let (moved, waiting) = (raw(5), raw(197).max(raw(198)));
        if moved.is_some() || waiting.is_some() {
            let sum = moved.unwrap_or(0).saturating_add(waiting.unwrap_or(0));
            h.media_errors = Some(sum);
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
}
