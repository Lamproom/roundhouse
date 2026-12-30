//! GPUs: NVIDIA through NVML (loaded at runtime, so a machine without the
//! driver just has no NVIDIA entries) and AMD through amdgpu's sysfs files.
//! The discrete card with the most memory comes first.

use super::{push_hist, read_small, HISTORY};
use crate::collect::hwmon::Temps;
use crate::model::Gpu;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const META_REFRESH: Duration = Duration::from_secs(300);
const AMD_REFRESH: Duration = Duration::from_secs(60);

#[cfg(all(target_os = "linux", feature = "nvml"))]
struct NvFanState {
    want: bool,
    stop: bool,
    fans: Vec<Option<f32>>,
    updated_at: Option<Instant>,
}

#[cfg(all(target_os = "linux", feature = "nvml"))]
const FAN_STALE: Duration = Duration::from_secs(30);

#[cfg(all(target_os = "linux", feature = "nvml"))]
struct NvFanPoller {
    shared: std::sync::Arc<(std::sync::Mutex<NvFanState>, std::sync::Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(all(target_os = "linux", feature = "nvml"))]
impl NvFanPoller {
    fn start() -> Self {
        let shared = std::sync::Arc::new((
            std::sync::Mutex::new(NvFanState {
                want: true,
                stop: false,
                fans: Vec::new(),
                updated_at: None,
            }),
            std::sync::Condvar::new(),
        ));
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("rh-nvml-fan".into())
            .spawn(move || {
                let nvml = loop {
                    let (want, stop) = {
                        let st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                        (st.want, st.stop)
                    };
                    if stop {
                        return;
                    }
                    if !want {
                        let st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                        drop(s.1.wait_while(st, |s| !s.want && !s.stop));
                        continue;
                    }
                    if let Ok(n) = nvml_wrapper::Nvml::init() {
                        break n;
                    }
                    let st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                    if st.stop {
                        return;
                    }
                    let _ =
                        s.1.wait_timeout_while(st, Duration::from_secs(30), |s| s.want && !s.stop);
                };
                let mut supported: Vec<bool> = Vec::new();
                let mut last_reset = Instant::now();
                loop {
                    let (want, stop) = {
                        let st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                        (st.want, st.stop)
                    };
                    if stop {
                        break;
                    }
                    if !want {
                        let st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                        drop(s.1.wait_while(st, |s| !s.want && !s.stop));
                        continue;
                    }
                    if last_reset.elapsed() >= META_REFRESH {
                        supported.fill(true);
                        last_reset = Instant::now();
                    }
                    let count = nvml.device_count().unwrap_or(0) as usize;
                    supported.resize(count, true);
                    let mut fans = Vec::with_capacity(count);
                    for (i, sup) in supported.iter_mut().enumerate() {
                        if !*sup {
                            fans.push(None);
                            continue;
                        }
                        let val = match nvml.device_by_index(i as u32).and_then(|d| d.fan_speed(0))
                        {
                            Ok(f) => Some(f as f32),
                            Err(nvml_wrapper::error::NvmlError::NotSupported) => {
                                *sup = false;
                                None
                            }
                            Err(_) => None,
                        };
                        fans.push(val);
                    }
                    let mut st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                    if st.want {
                        st.fans = fans;
                        st.updated_at = Some(Instant::now());
                    }
                    if st.stop {
                        break;
                    }
                    let _ =
                        s.1.wait_timeout_while(st, Duration::from_secs(5), |s| s.want && !s.stop);
                }
            })
            .ok();
        NvFanPoller { shared, thread }
    }

    fn set_want(&self, want: bool) {
        let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if st.want != want {
            st.want = want;
            if !want {
                st.fans.clear();
                st.updated_at = None;
            }
            self.shared.1.notify_all();
        }
    }

    fn get(&self, idx: usize) -> Option<f32> {
        let st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if st.updated_at.is_none_or(|t| t.elapsed() > FAN_STALE) {
            return None;
        }
        st.fans.get(idx).copied().flatten()
    }
}

#[cfg(all(target_os = "linux", feature = "nvml"))]
impl Drop for NvFanPoller {
    fn drop(&mut self) {
        {
            let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            self.shared.1.notify_all();
        }
        // Detach so a stuck driver call never blocks shutdown.
        let _ = self.thread.take();
    }
}

#[cfg(all(target_os = "linux", feature = "nvml"))]
struct NvStatic {
    id: String,
    name: String,
    temp_limit: Option<f32>,
    vram_total: Option<u64>,
    power_supported: bool,
}

struct CachedAmdCard {
    real: PathBuf,
    id: String,
    name: String,
    vram_total: Option<u64>,
    busy_path: PathBuf,
    #[cfg(unix)]
    busy_file: Option<File>,
    vram_used_path: PathBuf,
    #[cfg(unix)]
    vram_used_file: Option<File>,
}

#[derive(Default)]
pub struct GpuReader {
    #[cfg(all(target_os = "linux", feature = "nvml"))]
    nvml: Option<nvml_wrapper::Nvml>,
    nvml_tried: Option<Instant>,
    amd_cards: Vec<CachedAmdCard>,
    amd_discovered_at: Option<Instant>,
    /// Cached NVML static metadata (PCI bus id, name, slowdown temp, total VRAM).
    #[cfg(all(target_os = "linux", feature = "nvml"))]
    nv_static: HashMap<u32, NvStatic>,
    #[cfg(all(target_os = "linux", feature = "nvml"))]
    nv_meta_at: Option<Instant>,
    #[cfg(all(target_os = "linux", feature = "nvml"))]
    fan_poller: Option<NvFanPoller>,
    hist: HashMap<String, (VecDeque<f32>, VecDeque<f32>)>,
    /// Cards that have given a temperature, by id, with their names.
    known: BTreeMap<String, String>,
    unread: Vec<String>,
}

/// How often to try NVML again while NVIDIA's driver is loaded and it does
/// not open (a driver updated under a running kernel, a GPU still waking up).
#[cfg(all(target_os = "linux", feature = "nvml"))]
const NVML_RETRY: Duration = Duration::from_secs(60);

/// Whether the card with this PCI id is still on the bus. NVML writes the
/// domain with eight digits, sysfs with four.
fn on_the_bus(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    let short = id.get(id.len().saturating_sub(12)..).unwrap_or(&id);
    short.contains(':') && Path::new("/sys/bus/pci/devices").join(short).exists()
}

/// Notes which cards gave a temperature and returns the ones that did before
/// and now do not. A card taken off the bus (an unplugged eGPU) is forgotten.
fn went_quiet(
    known: &mut BTreeMap<String, String>,
    gpus: &[Gpu],
    here: impl Fn(&str) -> bool,
) -> Vec<String> {
    for g in gpus.iter().filter(|g| g.temp.is_some()) {
        if known.get(g.key_id()) != Some(&g.name) {
            known.insert(g.key_id().to_string(), g.name.clone());
        }
    }
    let reads = |id: &str| gpus.iter().any(|g| g.temp.is_some() && g.key_id() == id);
    known.retain(|id, _| reads(id) || here(id));
    known
        .iter()
        .filter(|(id, _)| !reads(id))
        .map(|(_, name)| name.clone())
        .collect()
}

/// Two cards of one model need names of their own: the history and the
/// lamp's rules go by name.
fn number(gpus: &mut [Gpu]) {
    if gpus.len() <= 1 {
        return;
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for g in gpus {
        let n = if let Some(n) = seen.get_mut(&g.name) {
            n
        } else {
            seen.entry(g.name.clone()).or_default()
        };
        *n += 1;
        if *n > 1 {
            g.name = format!("{} #{n}", g.name);
        }
    }
}

fn read_card_num<T: std::str::FromStr>(path: &Path, #[cfg(unix)] file: Option<&File>) -> Option<T> {
    #[cfg(unix)]
    if let Some(f) = file {
        use std::os::unix::fs::FileExt;
        let mut buf = [0u8; 32];
        let n = f.read_at(&mut buf, 0).ok()?;
        let s = std::str::from_utf8(&buf[..n]).ok()?;
        return s.trim().parse::<T>().ok();
    }
    let mut buf = [0u8; 32];
    read_small(path, &mut buf)?.trim().parse::<T>().ok()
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
        out.extend(self.amd(temps, deep, refresh));
        number(&mut out);
        for g in &mut out {
            let key = g.key_id();
            let (uh, th) = if let Some(pair) = self.hist.get_mut(key) {
                pair
            } else {
                self.hist.entry(key.to_string()).or_insert_with(|| {
                    (
                        VecDeque::with_capacity(HISTORY),
                        VecDeque::with_capacity(HISTORY),
                    )
                })
            };
            push_hist(uh, g.usage.unwrap_or(0.0));
            g.history = uh.iter().copied().collect();
            if let Some(t) = g.temp {
                push_hist(th, t);
                g.temp_history = th.iter().copied().collect();
            }
        }
        out.sort_by_key(|g| std::cmp::Reverse(g.vram_total.unwrap_or(0)));
        self.unread = went_quiet(&mut self.known, &out, on_the_bus);
        if self.nvml_shut() && self.unread.is_empty() {
            self.unread.push("NVIDIA GPU".into());
        }
        out
    }

    /// Cards that are here and gave no reading on the last sample.
    pub fn unread(&self) -> &[String] {
        &self.unread
    }

    /// NVIDIA's driver is loaded and its library does not open.
    #[cfg(all(target_os = "linux", feature = "nvml"))]
    fn nvml_shut(&self) -> bool {
        self.nvml.is_none() && Path::new("/proc/driver/nvidia/version").exists()
    }

    #[cfg(not(all(target_os = "linux", feature = "nvml")))]
    fn nvml_shut(&self) -> bool {
        false
    }

    #[cfg(all(target_os = "linux", feature = "nvml"))]
    fn nvidia(&mut self, deep: bool, want_fans: bool, _refresh: bool) -> Vec<Gpu> {
        use nvml_wrapper::bitmasks::device::ThrottleReasons;
        use nvml_wrapper::enum_wrappers::device::{TemperatureSensor, TemperatureThreshold};
        use nvml_wrapper::error::NvmlError;
        let again = match self.nvml_tried {
            None => true,
            Some(at) => self.nvml_shut() && at.elapsed() >= NVML_RETRY,
        };
        if self.nvml.is_none() && again {
            self.nvml_tried = Some(Instant::now());
            self.nvml = nvml_wrapper::Nvml::init().ok();
        }
        let Some(nvml) = &self.nvml else {
            return vec![];
        };
        if want_fans && self.fan_poller.is_none() {
            self.fan_poller = Some(NvFanPoller::start());
        }
        if let Some(poller) = &self.fan_poller {
            poller.set_want(want_fans);
        }
        let count = nvml.device_count().unwrap_or(0);
        let stale = self.nv_static.len() != count as usize
            || self.nv_meta_at.is_none_or(|t| t.elapsed() >= META_REFRESH);
        if stale {
            self.nv_meta_at = Some(Instant::now());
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
                    power_supported: true,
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
                    if stale {
                        meta.power_supported = true;
                    }
                }
                if let Some(m) = &mem {
                    meta.vram_total = Some(m.total);
                }
                let power_w = if deep && meta.power_supported {
                    match d.power_usage() {
                        Ok(mw) => Some(mw as f32 / 1000.0),
                        Err(NvmlError::NotSupported) => {
                            meta.power_supported = false;
                            None
                        }
                        Err(_) => None,
                    }
                } else {
                    None
                };
                let fan = if want_fans {
                    self.fan_poller.as_ref().and_then(|p| p.get(i as usize))
                } else {
                    None
                };
                Gpu {
                    id: meta.id.clone(),
                    temp_limit: meta.temp_limit,
                    name: meta.name.clone(),
                    vendor: "nvidia".into(),
                    usage: d.utilization_rates().ok().map(|u| u.gpu as f32),
                    temp: d.temperature(TemperatureSensor::Gpu).ok().map(|t| t as f32),
                    vram_used: mem.as_ref().map(|m| m.used),
                    vram_total: mem.as_ref().map(|m| m.total).or(meta.vram_total),
                    power_w,
                    fan,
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
        let _ = (self.nvml_tried, META_REFRESH);
        vec![]
    }

    fn discover_amd(&mut self) {
        self.amd_discovered_at = Some(Instant::now());
        self.amd_cards.clear();
        let Ok(rd) = std::fs::read_dir("/sys/class/drm") else {
            return;
        };
        let mut cards: Vec<PathBuf> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let s = name.to_str()?;
                let rest = s.strip_prefix("card")?;
                (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())).then(|| e.path())
            })
            .collect();
        cards.sort();
        let mut buf = [0u8; 32];
        let mut had_busy_err = false;
        for card in cards {
            let dev = card.join("device");
            if read_small(dev.join("vendor"), &mut buf).map(str::trim) != Some("0x1002") {
                continue;
            }
            let busy_path = dev.join("gpu_busy_percent");
            #[cfg(unix)]
            let busy_file = File::open(&busy_path).ok();
            if read_card_num::<f32>(
                &busy_path,
                #[cfg(unix)]
                busy_file.as_ref(),
            )
            .is_none()
            {
                if busy_path.exists() {
                    had_busy_err = true;
                }
                continue;
            }
            let real = std::fs::canonicalize(&dev).unwrap_or_else(|_| dev.clone());
            let id = real
                .file_name()
                .map(|n| crate::printable(&n.to_string_lossy()))
                .unwrap_or_default();
            let name = crate::printable(&amd_name(&dev));
            let vram_total = read_small(dev.join("mem_info_vram_total"), &mut buf)
                .and_then(|v| v.trim().parse::<u64>().ok());
            let vram_used_path = dev.join("mem_info_vram_used");
            #[cfg(unix)]
            let vram_used_file = File::open(&vram_used_path).ok();
            self.amd_cards.push(CachedAmdCard {
                real,
                id,
                name,
                vram_total,
                busy_path,
                #[cfg(unix)]
                busy_file,
                vram_used_path,
                #[cfg(unix)]
                vram_used_file,
            });
        }
        if had_busy_err {
            self.amd_discovered_at =
                Instant::now().checked_sub(AMD_REFRESH - Duration::from_secs(5));
        }
    }

    fn amd(&mut self, temps: &Temps, deep: bool, refresh: bool) -> Vec<Gpu> {
        if refresh
            || self
                .amd_discovered_at
                .is_none_or(|t| t.elapsed() >= AMD_REFRESH)
        {
            self.discover_amd();
        }
        let mut out = Vec::with_capacity(self.amd_cards.len());
        let mut err = false;
        for c in &self.amd_cards {
            let Some(busy) = read_card_num::<f32>(
                &c.busy_path,
                #[cfg(unix)]
                c.busy_file.as_ref(),
            ) else {
                err = true;
                continue;
            };
            let reading = temps
                .pci
                .iter()
                .find(|(p, _)| *p == c.real)
                .map(|(_, r)| *r);
            let vram_used = if deep {
                read_card_num::<u64>(
                    &c.vram_used_path,
                    #[cfg(unix)]
                    c.vram_used_file.as_ref(),
                )
            } else {
                None
            };
            out.push(Gpu {
                id: c.id.clone(),
                name: c.name.clone(),
                vendor: "amd".into(),
                usage: Some(busy),
                temp: reading.map(|r| r.temp),
                temp_limit: reading.and_then(|r| r.limit),
                vram_used,
                vram_total: c.vram_total,
                power_w: None,
                throttling: false,
                fan: None,
                history: vec![],
                temp_history: vec![],
            });
        }
        if err {
            self.amd_discovered_at = None;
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
    let mut buf = [0u8; 32];
    let Some(id_raw) = read_small(dev.join("device"), &mut buf) else {
        return "AMD GPU".into();
    };
    let id = id_raw.trim().trim_start_matches("0x").to_ascii_lowercase();
    for p in ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"] {
        let Ok(file) = File::open(p) else { continue };
        let mut reader = BufReader::with_capacity(8192, file);
        let mut line = Vec::with_capacity(128);
        let mut in_vendor = false;
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line.starts_with(b"#") || line == b"\n" {
                        continue;
                    }
                    if !line.starts_with(b"\t") {
                        if in_vendor {
                            // Passed vendor 1002 without a match; stop scanning.
                            break;
                        }
                        in_vendor = line.starts_with(b"1002");
                        continue;
                    }
                    if in_vendor && !line.starts_with(b"\t\t") {
                        let Ok(s) = std::str::from_utf8(&line) else {
                            continue;
                        };
                        let l = s.trim_start();
                        if let Some(rest) = l.strip_prefix(&id) {
                            let full = rest.trim();
                            return match (full.find('['), full.rfind(']')) {
                                (Some(a), Some(b)) if b > a => full[a + 1..b].to_string(),
                                _ => full.to_string(),
                            };
                        }
                    }
                }
            }
        }
        break;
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
            if in_vendor {
                break;
            }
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
