//! Drive health for a sample: what `rh smart check` saved, matched to the
//! drives here now, and whether the kernel has given up on an NVMe
//! controller. Small files only; nothing here asks a drive anything.

use super::{read, read_trim};
use crate::model::DriveHealth;
use crate::smart::{Checked, Saved, SmartHistory};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A drive SMART can be asked about: `nvme0n1`, `sda`.
#[derive(Debug, Clone, PartialEq)]
pub struct Drive {
    pub name: String,
    pub id: String,
    pub model: Option<String>,
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Every NVMe and SATA drive under `sys` that stays in the machine (no USB
/// sticks and card readers).
pub fn drives(sys: &Path) -> Vec<Drive> {
    let block = sys.join("block");
    names(&block)
        .into_iter()
        .filter(|n| n.starts_with("nvme") || n.starts_with("sd"))
        .filter(|n| n.bytes().all(|b| b.is_ascii_alphanumeric()))
        .filter_map(|name| {
            let dir = block.join(&name);
            if read_trim(dir.join("removable")).as_deref() == Some("1") {
                return None;
            }
            let model = read_trim(dir.join("device/model"));
            let id = read_trim(dir.join("wwid"))
                .or_else(|| read_trim(dir.join("device/wwid")))
                .unwrap_or_else(|| format!("{name} {}", model.as_deref().unwrap_or("")));
            Some(Drive { name, id, model })
        })
        .collect()
}

/// NVMe controllers the kernel gave up on: `nvme0`.
fn dead(sys: &Path) -> Vec<String> {
    let class = sys.join("class/nvme");
    names(&class)
        .into_iter()
        .filter(|n| read_trim(class.join(n).join("state")).as_deref() == Some("dead"))
        .collect()
}

/// The drives here now, each with its saved reading and multi-day stats.
fn merge(
    drives: Vec<Drive>,
    saved: &[Saved],
    history: &SmartHistory,
    dead: &[String],
    now: f64,
) -> Vec<DriveHealth> {
    let mut out: Vec<DriveHealth> = drives
        .into_iter()
        .map(|d| {
            let known = saved.iter().find(|s| s.id == d.id);
            let mut h = known.map(|s| s.health.clone()).unwrap_or_default();
            let (rate, delta, days) = history.stats_for(&d.id, now);
            h.id = d.id;
            h.write_rate_day = rate;
            h.write_delta_7d = delta;
            h.history_days = days;
            h.dead = dead.iter().any(|c| controls(c, &d.name));
            (h.name, h.model) = (d.name, d.model);
            h
        })
        .collect();
    // A dead controller's drive may be gone altogether.
    for c in dead {
        if !out.iter().any(|h| controls(c, &h.name)) {
            out.push(DriveHealth {
                name: c.clone(),
                dead: true,
                ..Default::default()
            });
        }
    }
    out
}

/// Whether `nvme0n1` is a drive of the controller `nvme0`, not of `nvme01`.
fn controls(controller: &str, drive: &str) -> bool {
    drive
        .strip_prefix(controller)
        .is_some_and(|rest| rest.starts_with(['n', 'c']))
}

pub struct Reader {
    file: PathBuf,
    history_file: PathBuf,
    sys: PathBuf,
    seen: Option<SystemTime>,
    history_seen: Option<SystemTime>,
    checked: Checked,
    history: SmartHistory,
}

impl Default for Reader {
    fn default() -> Reader {
        Reader {
            file: crate::paths::smart_file(),
            history_file: crate::paths::smart_history_file(),
            sys: "/sys".into(),
            seen: None,
            history_seen: None,
            checked: Checked::default(),
            history: SmartHistory::default(),
        }
    }
}

impl Reader {
    pub fn sample(&mut self) -> Vec<DriveHealth> {
        let at = std::fs::metadata(&self.file)
            .and_then(|m| m.modified())
            .ok();
        if at != self.seen {
            self.seen = at;
            self.checked = read(&self.file)
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
        }
        let hat = std::fs::metadata(&self.history_file)
            .and_then(|m| m.modified())
            .ok();
        if hat != self.history_seen {
            self.history_seen = hat;
            self.history = SmartHistory::load(&self.history_file);
        }
        merge(
            drives(&self.sys),
            &self.checked.drives,
            &self.history,
            &dead(&self.sys),
            crate::now(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_follows_its_drive_across_a_reboot() {
        let drive = |name: &str, id: &str| Drive {
            name: name.into(),
            id: id.into(),
            model: Some(format!("model {id}")),
        };
        let saved = [Saved {
            id: "eui.a".into(),
            health: DriveHealth {
                name: "nvme0n1".into(),
                at: 5.0,
                media_errors: Some(3),
                ..Default::default()
            },
        }];
        // The names swapped: the errors stay with the drive that has them.
        let now = vec![drive("nvme0n1", "eui.b"), drive("nvme1n1", "eui.a")];
        let h = merge(
            now,
            &saved,
            &SmartHistory::default(),
            &["nvme0".into(), "nvme7".into()],
            100.0,
        );
        assert_eq!((h[0].media_errors, h[0].at, h[0].dead), (None, 0.0, true));
        assert_eq!(
            (h[1].name.as_str(), h[1].media_errors),
            ("nvme1n1", Some(3))
        );
        assert_eq!(h[1].model.as_deref(), Some("model eui.a"));
        assert!(!h[1].dead);
        // One that vanished with its controller is still said.
        assert_eq!((h[2].name.as_str(), h[2].dead), ("nvme7", true));
        assert!(!controls("nvme1", "nvme10n1"));
    }
}
