//! A day of each vital sign, one point a minute: its low, its high and its
//! mean. The drawer's chart reads an hour or a day of it to say whether
//! today's heat is new. The daemon keeps it in memory, feeds it every
//! sample, and saves it to `$ROUNDHOUSE_STATE_DIR/trend.json` every ten
//! minutes and on the way out, so an upgrade or a restart keeps the day.

use crate::model::{Snapshot, Trend, TrendPoint, TrendSeries};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

/// How far back the trend reaches.
pub const KEEP: f64 = 24.0 * 3600.0;

/// One bucket's width, in seconds.
pub const BUCKET: f64 = 60.0;

/// The series the trend keeps, by the names the drawer asks for.
pub const SERIES: [&str; 6] = ["cpu", "cpu.temp", "gpu", "memory", "waiting", "network"];

pub fn file() -> PathBuf {
    crate::paths::state_dir().join("trend.json")
}

/// One minute of one series.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(from = "Saved", into = "Row")]
struct Bucket {
    /// The minute's start, in Unix seconds.
    t: f64,
    lo: f32,
    hi: f32,
    sum: f64,
    n: u32,
}

/// A bucket on disk: `[t, lo, hi, sum, n]`. A day is 8640 of them, so the
/// names it had until 0.13 were most of the file.
type Row = (f64, f32, f32, f64, u32);

#[derive(Deserialize)]
#[serde(untagged)]
enum Saved {
    Row(Row),
    Named {
        t: f64,
        lo: f32,
        hi: f32,
        sum: f64,
        n: u32,
    },
}

impl From<Saved> for Bucket {
    fn from(s: Saved) -> Bucket {
        let (t, lo, hi, sum, n) = match s {
            Saved::Row(r) => r,
            Saved::Named { t, lo, hi, sum, n } => (t, lo, hi, sum, n),
        };
        Bucket { t, lo, hi, sum, n }
    }
}

impl From<Bucket> for Row {
    fn from(b: Bucket) -> Row {
        // A thousandth is finer than any of these are read.
        (b.t, b.lo, b.hi, (b.sum * 1000.0).round() / 1000.0, b.n)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Trends {
    series: BTreeMap<String, VecDeque<Bucket>>,
}

impl Trends {
    /// Adds a snapshot's readings to their minutes.
    pub fn record(&mut self, s: &Snapshot) {
        let m = &s.machine;
        self.push("cpu", s.now, m.cpu.usage);
        self.push("memory", s.now, m.memory.used_pct());
        if let Some(t) = m.cpu.temp {
            self.push("cpu.temp", s.now, t);
        }
        if let Some(u) = m.gpus.first().and_then(|g| g.usage) {
            self.push("gpu", s.now, u);
        }
        if let Some((_, w)) = m.pressure.worst() {
            self.push("waiting", s.now, w);
        }
        // The daemon's first sample has no rate yet.
        if m.network.down_history.len() > 1 {
            self.push("network", s.now, m.network.down.max(m.network.up) as f32);
        }
    }

    fn push(&mut self, name: &str, now: f64, v: f32) {
        if !v.is_finite() {
            return;
        }
        let t = (now / BUCKET).floor() * BUCKET;
        let q = match self.series.get_mut(name) {
            Some(q) => q,
            None => self.series.entry(name.to_string()).or_default(),
        };
        while q.front().is_some_and(|b| b.t < now - KEEP) {
            q.pop_front();
        }
        match q.back_mut() {
            Some(b) if b.t == t => {
                b.lo = b.lo.min(v);
                b.hi = b.hi.max(v);
                b.sum += v as f64;
                b.n += 1;
            }
            _ => q.push_back(Bucket {
                t,
                lo: v,
                hi: v,
                sum: v as f64,
                n: 1,
            }),
        }
    }

    /// The last `span` seconds before `now`, one point every `step`
    /// seconds: each point's low and high are the lowest and highest
    /// reading in it, its mean the mean of them all.
    pub fn view(&self, span: f64, step: f64, now: f64) -> Trend {
        let step = step.max(BUCKET);
        let series = self
            .series
            .iter()
            .map(|(name, q)| {
                let cap = ((span / step).ceil() as usize + 2).min(q.len());
                let mut points: Vec<TrendPoint> = Vec::with_capacity(cap);
                let mut cur_sum = 0.0f64;
                let mut cur_n = 0u32;
                for b in q.iter().filter(|b| b.t + BUCKET > now - span) {
                    let t = (b.t / step).floor() * step;
                    match points.last_mut() {
                        Some(p) if p.t == t => {
                            p.lo = p.lo.min(b.lo);
                            p.hi = p.hi.max(b.hi);
                            cur_sum += b.sum;
                            cur_n += b.n;
                        }
                        _ => {
                            if let Some(prev) = points.last_mut() {
                                prev.mean = (cur_sum / cur_n.max(1) as f64) as f32;
                            }
                            cur_sum = b.sum;
                            cur_n = b.n;
                            points.push(TrendPoint {
                                t,
                                lo: b.lo,
                                hi: b.hi,
                                mean: 0.0,
                            });
                        }
                    }
                }
                if let Some(last) = points.last_mut() {
                    last.mean = (cur_sum / cur_n.max(1) as f64) as f32;
                }
                TrendSeries {
                    name: name.clone(),
                    points,
                }
            })
            .collect();
        Trend {
            span,
            step,
            end: now,
            series,
        }
    }

    /// The trend saved last, with minutes older than a day dropped; empty
    /// when there is none or it does not read.
    pub fn load(path: &Path, now: f64) -> Trends {
        let mut t: Trends = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        for q in t.series.values_mut() {
            q.retain(|b| b.t >= now - KEEP && b.n > 0 && b.lo.is_finite() && b.hi.is_finite());
        }
        t.series
            .retain(|n, q| SERIES.contains(&n.as_str()) && !q.is_empty());
        t
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        crate::paths::write_private_with(path, |f| {
            let mut w = std::io::BufWriter::with_capacity(64 * 1024, f);
            serde_json::to_writer(&mut w, self).map_err(std::io::Error::other)?;
            std::io::Write::flush(&mut w)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minute_keeps_its_low_high_and_mean() {
        let mut t = Trends::default();
        for (at, v) in [(600.0, 50.0), (610.0, 70.0), (650.0, 60.0), (660.0, 90.0)] {
            t.push("cpu.temp", at, v);
        }
        let v = t.view(3600.0, 60.0, 700.0);
        let s = &v.series[0];
        assert_eq!(s.name, "cpu.temp");
        assert_eq!(
            s.points,
            vec![
                TrendPoint {
                    t: 600.0,
                    lo: 50.0,
                    hi: 70.0,
                    mean: 60.0
                },
                TrendPoint {
                    t: 660.0,
                    lo: 90.0,
                    hi: 90.0,
                    mean: 90.0
                },
            ]
        );
    }

    #[test]
    fn wider_steps_fold_minutes_together_by_their_readings() {
        let mut t = Trends::default();
        // Twelve readings in the first minute, one in the second.
        for i in 0..12 {
            t.push("cpu", i as f64 * 5.0, 10.0);
        }
        t.push("cpu", 60.0, 100.0);
        let p = &t.view(KEEP, 900.0, 120.0).series[0].points;
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].lo, p[0].hi), (10.0, 100.0));
        // The mean weighs each reading, not each minute.
        assert!((p[0].mean - (12.0 * 10.0 + 100.0) / 13.0).abs() < 1e-4);
    }

    #[test]
    fn it_forgets_after_a_day_and_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("rh-trend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("trend.json");
        let mut t = Trends::default();
        t.push("memory", 0.0, 40.0);
        t.push("memory", KEEP + 120.0, 45.0);
        // The first minute fell out of the day.
        assert_eq!(t.series["memory"].len(), 1);
        t.push("bogus", KEEP + 120.0, 1.0);
        t.save(&path).unwrap();
        let back = Trends::load(&path, KEEP + 180.0);
        assert_eq!(back.series.len(), 1, "unknown series are dropped");
        assert_eq!(back.series["memory"], t.series["memory"]);
        // A file from before 0.13 names each number.
        let old = r#"{"series":{"memory":[{"t":86520.0,"lo":45.0,"hi":45.0,"sum":45.0,"n":1}]}}"#;
        std::fs::write(&path, old).unwrap();
        assert_eq!(
            Trends::load(&path, KEEP + 180.0).series["memory"],
            t.series["memory"]
        );
        // A day later still, nothing is left.
        assert!(Trends::load(&path, 3.0 * KEEP).series.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
