//! Multi-day directory growth tracking (`storage-growth.json`).
//!
//! `rh storage scan` (and `rh updates check`) walk `storage.watch_growth` with
//! per-root deadlines and record daily snapshots here. The daemon only reads
//! the saved JSON file when its mtime changes and never walks the disk.

use crate::model::{DirChild, DirGrowth, StorageGrowth};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const KEEP_DAYS: usize = 30;
const DAY_SECS: f64 = 86_400.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ScannedChild {
    pub name: String,
    pub path: String,
    pub bytes: u64,
    pub partial: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ScannedDir {
    pub path: String,
    pub label: String,
    pub bytes: u64,
    pub partial: bool,
    pub children: Vec<ScannedChild>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DayPoint {
    pub day: String,
    pub at: f64,
    pub bytes: u64,
    pub partial: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ScannedChild>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct DirSeries {
    pub path: String,
    pub label: String,
    pub points: Vec<DayPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct GrowthHistory {
    pub scanned_at: f64,
    pub dirs: Vec<DirSeries>,
}

impl GrowthHistory {
    pub fn load(path: &Path) -> GrowthHistory {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::paths::write_private(path, &bytes)
    }

    /// Merges a fresh scan, keeping at most one latest sample per UTC day and
    /// pruning past 30 days.
    pub fn record_scan(&mut self, scanned: Vec<ScannedDir>, now: f64) {
        if now > 0.0 {
            self.scanned_at = now;
        }
        let day = crate::smart::day_key(now);
        for d in scanned {
            let pos = self.dirs.iter().position(|s| s.path == d.path);
            let series = match pos {
                Some(i) => &mut self.dirs[i],
                None => {
                    self.dirs.push(DirSeries {
                        path: d.path.clone(),
                        label: d.label.clone(),
                        points: vec![],
                    });
                    self.dirs.last_mut().unwrap()
                }
            };
            series.label = d.label;
            let point = DayPoint {
                day: day.clone(),
                at: now,
                bytes: d.bytes,
                partial: d.partial,
                children: d.children,
            };
            if let Some(last) = series.points.iter_mut().find(|p| p.day == day) {
                *last = point;
            } else {
                series.points.push(point);
            }
            series
                .points
                .sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
            if series.points.len() > KEEP_DAYS {
                let drop_n = series.points.len() - KEEP_DAYS;
                series.points.drain(..drop_n);
            }
        }
    }

    /// Produces the snapshot summary with 24h and 7d growth deltas.
    pub fn to_snapshot(&self) -> StorageGrowth {
        let mut dirs: Vec<DirGrowth> = self
            .dirs
            .iter()
            .filter_map(|series| {
                let cur = series.points.last()?;
                let prev_24 = pick_baseline(&series.points, cur.at, DAY_SECS, 3600.0);
                let prev_7d = pick_baseline(&series.points, cur.at, 7.0 * DAY_SECS, 2.0 * DAY_SECS);
                let delta_24h = prev_24.map(|p| cur.bytes as i64 - p.bytes as i64);
                let delta_7d = prev_7d.map(|p| cur.bytes as i64 - p.bytes as i64);
                let top_children = cur
                    .children
                    .iter()
                    .map(|c| {
                        let c_delta = prev_24.and_then(|p| {
                            let old = p.children.iter().find(|oc| oc.name == c.name)?;
                            Some(c.bytes as i64 - old.bytes as i64)
                        });
                        DirChild {
                            name: c.name.clone(),
                            path: c.path.clone(),
                            bytes: c.bytes,
                            delta_24h: c_delta,
                            partial: c.partial,
                        }
                    })
                    .collect();
                Some(DirGrowth {
                    path: series.path.clone(),
                    label: series.label.clone(),
                    bytes: cur.bytes,
                    delta_24h,
                    delta_7d,
                    partial: cur.partial,
                    top_children,
                })
            })
            .collect();
        dirs.sort_by(|a, b| {
            b.delta_24h
                .unwrap_or(0)
                .cmp(&a.delta_24h.unwrap_or(0))
                .then_with(|| b.bytes.cmp(&a.bytes))
        });
        StorageGrowth {
            scanned_at: self.scanned_at,
            dirs,
        }
    }
}

fn pick_baseline(
    points: &[DayPoint],
    cur_at: f64,
    target_age: f64,
    min_age: f64,
) -> Option<&DayPoint> {
    if points.len() < 2 {
        return None;
    }
    let cutoff = cur_at - target_age;
    // Prefer the latest sample at or before `cutoff`; else the earliest sample
    // at least `min_age` older than `cur_at`.
    points
        .iter()
        .rev()
        .find(|p| p.at <= cutoff)
        .or_else(|| points.iter().find(|p| cur_at - p.at >= min_age))
}

/// Daemon-side mtime-watching reader for `storage-growth.json`.
pub struct Reader {
    file: PathBuf,
    seen: Option<SystemTime>,
    cached: Option<StorageGrowth>,
}

impl Default for Reader {
    fn default() -> Self {
        Self {
            file: crate::paths::storage_growth_file(),
            seen: None,
            cached: None,
        }
    }
}

impl Reader {
    pub fn sample(&mut self) -> Option<StorageGrowth> {
        let at = std::fs::metadata(&self.file)
            .and_then(|m| m.modified())
            .ok();
        if at != self.seen {
            self.seen = at;
            self.cached = at
                .map(|_| {
                    let h = GrowthHistory::load(&self.file);
                    h.to_snapshot()
                })
                .filter(|g| !g.dirs.is_empty());
        }
        self.cached.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_daily_points_and_computes_growth_and_shrinkage() {
        let day0 = 1_798_588_800.0;
        let mut hist = GrowthHistory::default();
        hist.record_scan(
            vec![ScannedDir {
                path: "/home/n/.t3".into(),
                label: "~/.t3".into(),
                bytes: 50_000,
                partial: false,
                children: vec![ScannedChild {
                    name: "userdata".into(),
                    path: "/home/n/.t3/userdata".into(),
                    bytes: 40_000,
                    partial: false,
                }],
            }],
            day0 - 7.0 * DAY_SECS,
        );
        hist.record_scan(
            vec![ScannedDir {
                path: "/home/n/.t3".into(),
                label: "~/.t3".into(),
                bytes: 60_000,
                partial: false,
                children: vec![ScannedChild {
                    name: "userdata".into(),
                    path: "/home/n/.t3/userdata".into(),
                    bytes: 55_000,
                    partial: false,
                }],
            }],
            day0 - DAY_SECS,
        );
        hist.record_scan(
            vec![ScannedDir {
                path: "/home/n/.t3".into(),
                label: "~/.t3".into(),
                bytes: 72_000,
                partial: true,
                children: vec![ScannedChild {
                    name: "userdata".into(),
                    path: "/home/n/.t3/userdata".into(),
                    bytes: 50_000,
                    partial: false,
                }],
            }],
            day0,
        );
        let snap = hist.to_snapshot();
        assert_eq!(snap.dirs.len(), 1);
        let d = &snap.dirs[0];
        assert_eq!(d.bytes, 72_000);
        assert_eq!(d.delta_24h, Some(12_000));
        assert_eq!(d.delta_7d, Some(22_000));
        assert!(d.partial);
        assert_eq!(d.top_children[0].delta_24h, Some(-5_000));
    }
}
