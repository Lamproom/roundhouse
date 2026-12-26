//! GPUs: NVIDIA through NVML (loaded at runtime, so a machine without the
//! driver just has no NVIDIA entries) and AMD through amdgpu's sysfs files.
//! The discrete card with the most memory comes first.

use super::{push_hist, read_trim};
use crate::collect::hwmon::Temps;
use crate::model::Gpu;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

#[cfg(all(target_os = "linux", feature = "nvml"))]
const NV_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(all(target_os = "linux", feature = "nvml"))]
struct NvStatic {
    id: String,
    name: String,
    temp_limit: Option<f32>,
    vram_total: Option<u64>,
}

#[derive(Default)]
pub struct GpuReader {
    #[cfg(all(target_os = "linux", feature = "nvml"))]
    nvml: Option<nvml_wrapper::Nvml>,
    nvml_tried: bool,
    names: HashMap<PathBuf, String>,
    /// Cached NVML static metadata (PCI bus id, name, slowdown temp, total VRAM).
    #[cfg(all(target_os = "linux", feature = "nvml"))]
    nv_static: HashMap<u32, NvStatic>,
    #[cfg(all(target_os = "linux", feature = "nvml"))]
    nv_meta_at: Option<std::time::Instant>,
    hist: HashMap<String, VecDeque<f32>>,
    temp_hist: HashMap<String, VecDeque<f32>>,
}

/// Two cards of one model need names of their own: the history and the
/// lamp's rules go by name.
fn number(gpus: &mut [Gpu]) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for g in gpus {
        let n = seen.entry(g.name.clone()).or_default();
        *n += 1;
        if *n > 1 {
            g.name = format!("{} #{n}", g.name);
        }
    }
}

impl GpuReader {
    pub fn sample(
        &mut self,
        temps: &Temps,
        deep: bool,
        want_fans: bool,
        refresh: bool,
    ) -> Vec<Gpu> {
        let mut out = self.nvidia(deep, want_fans, refresh);
        out.extend(self.amd(temps));
        number(&mut out);
        for g in &mut out {
            let h = self.hist.entry(g.key_id().to_string()).or_default();
            push_hist(h, g.usage.unwrap_or(0.0));
            g.history = h.iter().copied().collect();
            if let Some(t) = g.temp {
                let h = self.temp_hist.entry(g.key_id().to_string()).or_default();
                push_hist(h, t);
                g.temp_history = h.iter().copied().collect();
            }
        }
        out.sort_by_key(|g| std::cmp::Reverse(g.vram_total.unwrap_or(0)));
        out
    }

    #[cfg(all(target_os = "linux", feature = "nvml"))]
    fn nvidia(&mut self, deep: bool, want_fans: bool, refresh: bool) -> Vec<Gpu> {
        use nvml_wrapper::bitmasks::device::ThrottleReasons;
        use nvml_wrapper::enum_wrappers::device::{TemperatureSensor, TemperatureThreshold};
        if !self.nvml_tried {
            self.nvml_tried = true;
            self.nvml = nvml_wrapper::Nvml::init().ok();
        }
        let Some(nvml) = &self.nvml else {
            return vec![];
        };
        let count = nvml.device_count().unwrap_or(0);
        let stale = refresh
            || self.nv_static.len() != count as usize
            || self.nv_meta_at.is_none_or(|t| t.elapsed() >= NV_REFRESH);
        if stale {
            self.nv_meta_at = Some(std::time::Instant::now());
        }
        let mut had_error = false;
        let out: Vec<Gpu> = (0..count)
            .filter_map(|i| match nvml.device_by_index(i) {
                Ok(d) => Some((i, d)),
                Err(_) => {
                    had_error = true;
                    None
                }
            })
            .map(|(i, d)| {
                let mem = deep.then(|| d.memory_info().ok()).flatten();
                let meta = self.nv_static.entry(i).or_insert_with(|| NvStatic {
                    id: String::new(),
                    name: "NVIDIA GPU".into(),
                    temp_limit: None,
                    vram_total: None,
                });
                if stale || meta.id.is_empty() {
                    if let Ok(p) = d.pci_info() {
                        meta.id = crate::printable(&p.bus_id);
                    }
                    if let Ok(n) = d.name() {
                        meta.name = crate::printable(&short_gpu(&n));
                    }
                    if meta.temp_limit.is_none() || stale {
                        meta.temp_limit = d
                            .temperature_threshold(TemperatureThreshold::Slowdown)
                            .ok()
                            .map(|t| t as f32)
                            .or(meta.temp_limit);
                    }
                    if meta.vram_total.is_none() {
                        meta.vram_total = mem
                            .as_ref()
                            .map(|m| m.total)
                            .or_else(|| d.memory_info().ok().map(|m| m.total));
                    }
                }
                if let Some(m) = &mem {
                    meta.vram_total = Some(m.total);
                }
                Gpu {
                    id: meta.id.clone(),
                    temp_limit: meta.temp_limit,
                    name: meta.name.clone(),
                    vendor: "nvidia".into(),
                    usage: d.utilization_rates().ok().map(|u| u.gpu as f32),
                    temp: d.temperature(TemperatureSensor::Gpu).ok().map(|t| t as f32),
                    vram_used: mem.as_ref().map(|m| m.used),
                    vram_total: mem.as_ref().map(|m| m.total).or(meta.vram_total),
                    power_w: if deep {
                        d.power_usage().ok().map(|mw| mw as f32 / 1000.0)
                    } else {
                        None
                    },
                    fan: if want_fans {
                        d.fan_speed(0).ok().map(|f| f as f32)
                    } else {
                        None
                    },
                    throttling: d.current_throttle_reasons().is_ok_and(|r| {
                        r.intersects(
                            ThrottleReasons::HW_THERMAL_SLOWDOWN
                                | ThrottleReasons::SW_THERMAL_SLOWDOWN,
                        )
                    }),
                    history: vec![],
                    temp_history: vec![],
                }
            })
            .collect();
        self.nv_static.retain(|i, _| *i < count);
        if had_error {
            self.nv_meta_at = None;
        }
        out
    }

    #[cfg(not(all(target_os = "linux", feature = "nvml")))]
    fn nvidia(&mut self, _deep: bool, _want_fans: bool, _refresh: bool) -> Vec<Gpu> {
        let _ = self.nvml_tried;
        vec![]
    }

    fn amd(&mut self, temps: &Temps) -> Vec<Gpu> {
        let mut out = vec![];
        let Ok(rd) = std::fs::read_dir("/sys/class/drm") else {
            return out;
        };
        let mut cards: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let n = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                n.starts_with("card") && n[4..].chars().all(|c| c.is_ascii_digit())
            })
            .collect();
        cards.sort();
        for card in cards {
            let dev = card.join("device");
            if read_trim(dev.join("vendor")).as_deref() != Some("0x1002") {
                continue;
            }
            let Some(busy) =
                read_trim(dev.join("gpu_busy_percent")).and_then(|v| v.parse::<f32>().ok())
            else {
                continue;
            };
            let real = std::fs::canonicalize(&dev).unwrap_or(dev.clone());
            let id = real
                .file_name()
                .map(|n| crate::printable(&n.to_string_lossy()))
                .unwrap_or_default();
            let name = self
                .names
                .entry(real.clone())
                .or_insert_with(|| crate::printable(&amd_name(&dev)))
                .clone();
            let reading = temps.pci.iter().find(|(p, _)| *p == real).map(|(_, r)| *r);
            let num = |f: &str| read_trim(dev.join(f)).and_then(|v| v.parse::<u64>().ok());
            out.push(Gpu {
                id,
                name,
                vendor: "amd".into(),
                usage: Some(busy),
                temp: reading.map(|r| r.temp),
                temp_limit: reading.and_then(|r| r.limit),
                vram_used: num("mem_info_vram_used"),
                vram_total: num("mem_info_vram_total"),
                power_w: None,
                throttling: false,
                fan: None,
                history: vec![],
                temp_history: vec![],
            });
        }
        out
    }
}

/// "NVIDIA GeForce RTX 3080" reads as "RTX 3080".
pub fn short_gpu(name: &str) -> String {
    let s: Vec<&str> = name
        .split_whitespace()
        .filter(|w| !matches!(*w, "NVIDIA" | "GeForce" | "AMD" | "ATI"))
        .collect();
    let s = s.join(" ");
    let s = s.trim_start_matches('[').trim_end_matches(']').to_string();
    if s.is_empty() {
        name.to_string()
    } else {
        s
    }
}

/// The marketing name from the PCI ID database, which hwdata installs on
/// Arch: "Granite Ridge [Radeon 610M]" reads as "Radeon 610M".
fn amd_name(dev: &Path) -> String {
    let id = read_trim(dev.join("device")).map(|d| d.trim_start_matches("0x").to_lowercase());
    let db = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok());
    if let (Some(id), Some(db)) = (id, db) {
        if let Some(name) = pci_name(&db, "1002", &id) {
            return name;
        }
    }
    "AMD GPU".into()
}

pub fn pci_name(db: &str, vendor: &str, device: &str) -> Option<String> {
    let mut in_vendor = false;
    for line in db.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            in_vendor = line.starts_with(vendor);
            continue;
        }
        if in_vendor && !line.starts_with("\t\t") {
            let l = line.trim_start();
            if let Some(rest) = l.strip_prefix(device) {
                let full = rest.trim();
                let short = match (full.find('['), full.rfind(']')) {
                    (Some(a), Some(b)) if b > a => full[a + 1..b].to_string(),
                    _ => full.to_string(),
                };
                return Some(short);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twins_get_numbers() {
        let mut g = ["RTX 3090", "RTX 3090", "RX 6600"].map(|n| Gpu {
            name: n.into(),
            ..Default::default()
        });
        number(&mut g);
        assert_eq!(g.map(|g| g.name), ["RTX 3090", "RTX 3090 #2", "RX 6600"]);
    }

    #[test]
    fn names() {
        assert_eq!(short_gpu("NVIDIA GeForce RTX 3080"), "RTX 3080");
        let db = "1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t13c0  Granite Ridge [Radeon 610M]\n\t\t1043 8877  sub\n10de  NVIDIA Corporation\n\t2206  GA102 [GeForce RTX 3080]\n";
        assert_eq!(pci_name(db, "1002", "13c0").as_deref(), Some("Radeon 610M"));
        assert_eq!(pci_name(db, "1002", "2206"), None);
    }
}
