//! Temperatures from `/sys/class/hwmon`: the CPU package, each NVMe or SATA
//! drive (matched to its block device) and each AMD GPU (matched to its PCI
//! device, for the GPU collector). Each reading carries the limit the
//! hardware reports for itself, when it reports one.

use super::{read_small, read_trim};
#[cfg(unix)]
use std::fs::File;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_secs(60);
const ERROR_REFRESH: Duration = Duration::from_secs(5);
#[cfg(unix)]
const DRIVE_TEMP_STALE: Duration = Duration::from_secs(60);
#[cfg(unix)]
const DRIVE_FAST_THRESHOLD: Duration = Duration::from_millis(2);
#[cfg(unix)]
const DRIVE_SYNC_BUDGET: Duration = Duration::from_millis(50);
#[cfg(unix)]
const DRIVE_PREFETCH_FRESH: Duration = Duration::from_secs(2);

/// One sensor: its temperature and the point where the part protects itself
/// (throttles), both in °C.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Reading {
    pub temp: f32,
    pub limit: Option<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct Temps {
    pub cpu: Option<Reading>,
    /// Block device name (`nvme0n1`, `sda`) and its reading.
    pub drives: Vec<(String, Reading)>,
    /// Resolved PCI device path and its reading (amdgpu "edge").
    pub pci: Vec<(PathBuf, Reading)>,
    /// Every spinning fan: its label (or "chip fanN") and speed in RPM.
    pub fans: Vec<(String, u32)>,
}

/// The fans on one hwmon chip that are spinning. Headers with nothing on
/// them read 0 and are left out.
#[cfg(test)]
fn fans(dir: &Path, chip: &str) -> Vec<(String, u32)> {
    (1..=12)
        .filter_map(|n| {
            let rpm = read_trim(dir.join(format!("fan{n}_input")))?
                .parse::<u32>()
                .ok()
                .filter(|r| *r > 0)?;
            let name = read_trim(dir.join(format!("fan{n}_label")))
                .unwrap_or_else(|| format!("{chip} fan{n}"));
            Some((name, rpm))
        })
        .collect()
}

fn parse_millideg(s: &str) -> Option<f32> {
    s.trim().parse::<f32>().ok().map(|v| v / 1000.0)
}

fn millideg(path: &Path) -> Option<f32> {
    let mut buf = [0u8; 32];
    parse_millideg(read_small(path, &mut buf)?)
}

#[cfg(unix)]
fn read_fd_small(file: &File, buf: &mut [u8; 32]) -> Option<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, 0).ok()
}

fn read_millideg_cached(c: &CachedTemp) -> Option<f32> {
    #[cfg(unix)]
    if let Some(f) = &c.file {
        let mut buf = [0u8; 32];
        let n = read_fd_small(f, &mut buf)?;
        let s = std::str::from_utf8(&buf[..n]).ok()?;
        return parse_millideg(s);
    }
    millideg(&c.path)
}

fn read_u32_cached(c: &CachedFan) -> Option<u32> {
    #[cfg(unix)]
    if let Some(f) = &c.file {
        let mut buf = [0u8; 32];
        let n = read_fd_small(f, &mut buf)?;
        let s = std::str::from_utf8(&buf[..n]).ok()?;
        return s.trim().parse::<u32>().ok();
    }
    let mut buf = [0u8; 32];
    read_small(&c.path, &mut buf)?.trim().parse::<u32>().ok()
}

fn parse_index(name: &str, prefix: &str, suffix: &str) -> Option<usize> {
    let mid = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    let n: usize = mid.parse().ok()?;
    (n >= 1).then_some(n)
}

/// The `N` of the `tempN_input` whose `tempN_label` is one of `labels`, else
/// 1.
#[cfg(test)]
fn sensor(dir: &Path, labels: &[&str]) -> usize {
    if labels.is_empty() {
        return 1;
    }
    (1..=16)
        .find(|n| {
            read_trim(dir.join(format!("temp{n}_label")))
                .is_some_and(|l| labels.iter().any(|x| l.eq_ignore_ascii_case(x)))
        })
        .unwrap_or(1)
}

/// Drives report 65261.85°C for "no limit" on their extra sensors, and some
/// chips report 0; anything outside this range is not a real limit.
fn plausible(limit: f32) -> bool {
    (40.0..=150.0).contains(&limit)
}

/// Sensor `n` of `dir`, with its limit taken from the first of `limits`
/// (`max`, `crit`) that holds a believable value.
#[cfg(test)]
fn reading(dir: &Path, labels: &[&str], limits: &[&str]) -> Option<Reading> {
    let n = sensor(dir, labels);
    let temp = millideg(&dir.join(format!("temp{n}_input")))?;
    let limit = limits
        .iter()
        .filter_map(|l| millideg(&dir.join(format!("temp{n}_{l}"))))
        .find(|v| plausible(*v));
    Some(Reading { temp, limit })
}

/// TjMax for AMD CPUs whose limit is not the usual 95°C. `k10temp` does not
/// report one, so it comes from AMD's spec sheets by model.
pub fn amd_tjmax(model: &str) -> Option<f32> {
    for w in model.split_whitespace() {
        if matches!(w, "7800X3D" | "7900X3D" | "7950X3D") {
            return Some(89.0);
        }
        if matches!(
            w,
            "5800X3D"
                | "5700X3D"
                | "5600X3D"
                | "5950X"
                | "5900XT"
                | "5900X"
                | "5800XT"
                | "5800X"
                | "5700X"
        ) {
            return Some(90.0);
        }
    }
    None
}

/// Block devices under a device directory: NVMe namespaces next to the
/// controller (`nvme0` has `nvme0n1`), or `block/sdX` under a SCSI device.
#[cfg(unix)]
fn block_names(dev: &Path) -> Vec<String> {
    let mut out = vec![];
    let prefix = dev
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| format!("{s}n"));
    if let (Some(prefix), Ok(rd)) = (prefix, std::fs::read_dir(dev)) {
        for e in rd.flatten() {
            if let Some(name) = e.file_name().to_str() {
                if name.starts_with(&prefix) {
                    out.push(name.to_string());
                }
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(dev.join("block")) {
        out.extend(
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned()),
        );
    }
    out.sort();
    out
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ScanOpts {
    pub drives: bool,
    pub drives_prefetch: bool,
    pub drives_sync: bool,
    pub fans: bool,
    pub refresh: bool,
}

#[derive(Debug, Clone)]
struct CachedTemp {
    path: PathBuf,
    #[cfg(unix)]
    file: Option<Arc<File>>,
    limit: Option<f32>,
}

#[derive(Debug)]
struct CachedFan {
    path: PathBuf,
    #[cfg(unix)]
    file: Option<File>,
    name: String,
}

/// One drive's hwmon chip. Discovery only notes where it is: opening its
/// files, and reading its label or limits, can wait on the drive itself, so
/// that is the worker's to do.
#[cfg(unix)]
#[derive(Debug)]
struct DriveSensor {
    /// The block devices it speaks for.
    names: Vec<String>,
    dir: PathBuf,
    mask: TempMask,
}

/// The worker's open sensors, for as long as discovery hands it the same list.
#[cfg(unix)]
struct OpenDrives {
    of: Arc<[DriveSensor]>,
    sensors: Vec<Option<CachedTemp>>,
}

#[cfg(unix)]
impl OpenDrives {
    /// Reads every drive, opening them first when the list is new. True when
    /// one that used to answer did not.
    fn read(&mut self, drives: &Arc<[DriveSensor]>) -> (Vec<(String, Reading)>, bool) {
        let fresh = !Arc::ptr_eq(&self.of, drives);
        if fresh {
            self.of = drives.clone();
            self.sensors.clear();
        }
        let mut out = Vec::with_capacity(drives.len());
        let mut err = false;
        for (i, d) in drives.iter().enumerate() {
            let temp = if fresh {
                // NVMe `max` is the drive's warning threshold (WCTEMP), where
                // it starts to throttle; `crit` (CCTEMP) is past that.
                let found = discover_temp(&d.dir, &["Composite"], &["max", "crit"], d.mask);
                let temp = found.as_ref().map(|(_, t)| *t);
                self.sensors.push(found.map(|(c, _)| c));
                temp
            } else {
                let c = self.sensors.get(i).and_then(Option::as_ref);
                let temp = c.and_then(read_millideg_cached);
                err |= c.is_some() && temp.is_none();
                temp
            };
            let limit = self
                .sensors
                .get(i)
                .and_then(Option::as_ref)
                .and_then(|c| c.limit);
            if let Some(temp) = temp {
                out.extend(d.names.iter().map(|n| (n.clone(), Reading { temp, limit })));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        (out, err)
    }
}

#[cfg(unix)]
type DriveTempSample = (Instant, Duration, Vec<(String, Reading)>, bool);

#[cfg(unix)]
type DriveTempResult = (u64, DriveTempSample);

#[cfg(unix)]
struct DriveTempJob {
    drives: Arc<[DriveSensor]>,
    req_gen: u64,
    job_gen: u64,
    stop: bool,
    busy: bool,
    result: Option<DriveTempResult>,
}

#[cfg(unix)]
struct DriveTempWorker {
    shared: Arc<(std::sync::Mutex<DriveTempJob>, std::sync::Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl std::fmt::Debug for DriveTempWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DriveTempWorker")
    }
}

#[cfg(unix)]
impl DriveTempWorker {
    fn start() -> Self {
        let shared = Arc::new((
            std::sync::Mutex::new(DriveTempJob {
                drives: Arc::from([]),
                req_gen: 0,
                job_gen: 0,
                stop: false,
                busy: false,
                result: None,
            }),
            std::sync::Condvar::new(),
        ));
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("rh-drive-temp".into())
            .spawn(move || {
                let mut open = OpenDrives {
                    of: Arc::from([]),
                    sensors: vec![],
                };
                loop {
                    let (drives, job_gen) = {
                        let mut st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                        st =
                            s.1.wait_while(st, |j| !j.stop && j.drives.is_empty())
                                .unwrap_or_else(|e| e.into_inner());
                        if st.stop {
                            break;
                        }
                        (std::mem::replace(&mut st.drives, Arc::from([])), st.job_gen)
                    };
                    let t0 = Instant::now();
                    let (out, err) = open.read(&drives);
                    let took = t0.elapsed();
                    let mut st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                    if job_gen == st.req_gen {
                        st.result = Some((job_gen, (Instant::now(), took, out, err)));
                    }
                    st.busy = false;
                    s.1.notify_all();
                }
            })
            .ok();
        DriveTempWorker { shared, thread }
    }

    fn invalidate(&self) {
        let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        st.req_gen = st.req_gen.wrapping_add(1);
        st.result = None;
    }

    fn kick_if_idle(&self, drives: &Arc<[DriveSensor]>) {
        let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        let has_fresh = st
            .result
            .as_ref()
            .is_some_and(|r| r.0 == st.req_gen && r.1 .0.elapsed() < DRIVE_PREFETCH_FRESH);
        if !st.busy && !drives.is_empty() && !has_fresh {
            st.req_gen = st.req_gen.wrapping_add(1);
            st.job_gen = st.req_gen;
            st.drives = drives.clone();
            st.busy = true;
            self.shared.1.notify_all();
        }
    }

    fn try_harvest(&self) -> Option<DriveTempSample> {
        let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        let (gen, sample) = st.result.take()?;
        (gen == st.req_gen).then_some(sample)
    }

    fn read_with_budget(
        &self,
        drives: &Arc<[DriveSensor]>,
        budget: Duration,
    ) -> Option<DriveTempSample> {
        let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .result
            .as_ref()
            .is_some_and(|r| r.0 == st.req_gen && r.1 .0.elapsed() < DRIVE_PREFETCH_FRESH)
        {
            return st.result.take().map(|r| r.1);
        }
        if !st.busy && !drives.is_empty() {
            st.req_gen = st.req_gen.wrapping_add(1);
            st.job_gen = st.req_gen;
            st.drives = drives.clone();
            st.busy = true;
            st.result = None;
            self.shared.1.notify_all();
        }
        let want_gen = st.req_gen;
        if budget > Duration::ZERO && st.result.as_ref().is_none_or(|r| r.0 != want_gen) {
            let (guard, _) = self
                .shared
                .1
                .wait_timeout_while(st, budget, |j| {
                    !j.stop && j.result.as_ref().is_none_or(|r| r.0 != want_gen)
                })
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
        if st.result.as_ref().is_some_and(|r| r.0 == want_gen) {
            st.result.take().map(|r| r.1)
        } else {
            None
        }
    }
}

#[cfg(unix)]
impl Drop for DriveTempWorker {
    fn drop(&mut self) {
        {
            let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            self.shared.1.notify_all();
        }
        // Detach so a hung NVMe sysfs read never stalls drop.
        let _ = self.thread.take();
    }
}

/// Caches discovered hwmon sensor paths, open fds, labels, limits, and drive
/// mappings, refreshing periodically, on drawer open, or after a read error.
#[derive(Debug, Default)]
pub struct HwmonReader {
    discovered_at: Option<Instant>,
    cpu: Option<CachedTemp>,
    #[cfg(unix)]
    drives: Arc<[DriveSensor]>,
    #[cfg(unix)]
    last_drives: Vec<(String, Reading)>,
    #[cfg(unix)]
    last_drives_at: Option<Instant>,
    #[cfg(unix)]
    last_drive_took: Duration,
    #[cfg(unix)]
    drive_worker: Option<DriveTempWorker>,
    pci: Vec<(PathBuf, CachedTemp)>,
    fans: Vec<CachedFan>,
}

impl HwmonReader {
    pub fn sample(&mut self, opts: ScanOpts) -> Temps {
        self.read_from(Path::new("/sys/class/hwmon"), opts)
    }

    pub fn read_from(&mut self, root: &Path, opts: ScanOpts) -> Temps {
        let stale = self.discovered_at.is_none_or(|t| t.elapsed() >= REFRESH);
        if stale || opts.refresh {
            return self.discover(root, opts);
        }
        let (mut temps, err) = self.read_cached(opts);
        if err
            && self
                .discovered_at
                .is_some_and(|t| t.elapsed() >= ERROR_REFRESH)
        {
            temps = self.discover(root, opts);
        }
        temps
    }

    fn discover(&mut self, root: &Path, opts: ScanOpts) -> Temps {
        #[cfg(unix)]
        if let Some(w) = &self.drive_worker {
            w.invalidate();
        }
        self.discovered_at = Some(Instant::now());
        self.cpu = None;
        #[cfg(unix)]
        let mut drives = vec![];
        self.pci.clear();
        self.fans.clear();
        let mut initial = Temps::default();
        let Ok(rd) = std::fs::read_dir(root) else {
            #[cfg(unix)]
            {
                self.drives = Arc::from([]);
                self.last_drives.clear();
            }
            return initial;
        };
        let mut name_buf = [0u8; 64];
        for e in rd.flatten() {
            let dir = e.path();
            let Some(name_str) = read_small(dir.join("name"), &mut name_buf) else {
                continue;
            };
            let name = name_str.trim();
            // Single read_dir per chip replaces 12 fan + 16 temp label probes.
            let mut fan_inputs = 0u16;
            let mut fan_labels = 0u16;
            let mut temp_labels = 0u16;
            let mut temp_max = 0u16;
            let mut temp_crit = 0u16;
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for ent in entries.flatten() {
                    let fname = ent.file_name();
                    let Some(s) = fname.to_str() else { continue };
                    if let Some(n) = parse_index(s, "fan", "_input").filter(|n| *n <= 12) {
                        fan_inputs |= 1 << (n - 1);
                    } else if let Some(n) = parse_index(s, "fan", "_label").filter(|n| *n <= 12) {
                        fan_labels |= 1 << (n - 1);
                    } else if let Some(n) = parse_index(s, "temp", "_label").filter(|n| *n <= 16) {
                        temp_labels |= 1 << (n - 1);
                    } else if let Some(n) = parse_index(s, "temp", "_max").filter(|n| *n <= 16) {
                        temp_max |= 1 << (n - 1);
                    } else if let Some(n) = parse_index(s, "temp", "_crit").filter(|n| *n <= 16) {
                        temp_crit |= 1 << (n - 1);
                    }
                }
            }
            for n in 1..=12 {
                if fan_inputs & (1 << (n - 1)) == 0 {
                    continue;
                }
                let path = dir.join(format!("fan{n}_input"));
                let label = if fan_labels & (1 << (n - 1)) != 0 {
                    read_trim(dir.join(format!("fan{n}_label")))
                        .unwrap_or_else(|| format!("{name} fan{n}"))
                } else {
                    format!("{name} fan{n}")
                };
                #[cfg(unix)]
                let file = File::open(&path).ok();
                let cf = CachedFan {
                    path,
                    #[cfg(unix)]
                    file,
                    name: label,
                };
                if opts.fans {
                    if let Some(rpm) = read_u32_cached(&cf).filter(|r| *r > 0) {
                        initial.fans.push((cf.name.clone(), rpm));
                    }
                }
                self.fans.push(cf);
            }
            let mask = TempMask {
                labels: temp_labels,
                max: temp_max,
                crit: temp_crit,
            };
            match name {
                "k10temp" | "zenpower" => {
                    if self.cpu.is_none() {
                        if let Some((cached, temp)) =
                            discover_temp(&dir, &["Tctl", "Tdie"], &[], mask)
                        {
                            initial.cpu = Some(Reading {
                                temp,
                                limit: cached.limit,
                            });
                            self.cpu = Some(cached);
                        }
                    }
                }
                "coretemp" => {
                    // `crit` is TjMax; `max` is where Core 2 turned the fans up.
                    if self.cpu.is_none() {
                        if let Some((cached, temp)) =
                            discover_temp(&dir, &["Package id 0"], &["crit"], mask)
                        {
                            initial.cpu = Some(Reading {
                                temp,
                                limit: cached.limit,
                            });
                            self.cpu = Some(cached);
                        }
                    }
                }
                "cpu_thermal" => {
                    if self.cpu.is_none() {
                        if let Some((cached, temp)) = discover_temp(&dir, &[], &["crit"], mask) {
                            initial.cpu = Some(Reading {
                                temp,
                                limit: cached.limit,
                            });
                            self.cpu = Some(cached);
                        }
                    }
                }
                #[cfg(unix)]
                "nvme" | "drivetemp" => {
                    if let Ok(dev) = std::fs::canonicalize(dir.join("device")) {
                        drives.push(DriveSensor {
                            names: block_names(&dev),
                            dir,
                            mask,
                        });
                    }
                }
                "amdgpu" => {
                    if let (Ok(dev), Some((cached, temp))) = (
                        std::fs::canonicalize(dir.join("device")),
                        discover_temp(&dir, &["edge"], &["crit"], mask),
                    ) {
                        initial.pci.push((
                            dev.clone(),
                            Reading {
                                temp,
                                limit: cached.limit,
                            },
                        ));
                        self.pci.push((dev, cached));
                    }
                }
                _ => {}
            }
        }
        #[cfg(unix)]
        {
            self.drives = drives.into();
            self.read_drives(opts, &mut initial);
        }
        self.fans.sort_by(|a, b| a.name.cmp(&b.name));
        if opts.fans {
            initial.fans.sort();
        }
        initial
    }

    /// Asks the worker for the drives' temperatures, waiting at most
    /// `DRIVE_SYNC_BUDGET`; until it answers, the last ones stand for a
    /// minute. True when a drive that used to answer did not.
    #[cfg(unix)]
    fn read_drives(&mut self, opts: ScanOpts, t: &mut Temps) -> bool {
        let mut err = false;
        if (opts.drives || opts.drives_prefetch)
            && self.drive_worker.is_none()
            && !self.drives.is_empty()
        {
            self.drive_worker = Some(DriveTempWorker::start());
        }
        let got = self.drive_worker.as_ref().and_then(|w| {
            if !opts.drives {
                return w.try_harvest();
            }
            let wait = opts.drives_sync || self.last_drive_took <= DRIVE_FAST_THRESHOLD;
            let budget = if wait {
                DRIVE_SYNC_BUDGET
            } else {
                Duration::ZERO
            };
            w.read_with_budget(&self.drives, budget)
        });
        if let Some((at, took, vals, derr)) = got {
            self.last_drives = vals;
            self.last_drives_at = Some(at);
            self.last_drive_took = took;
            err = derr;
        }
        if opts.drives {
            if self
                .last_drives_at
                .is_some_and(|at| at.elapsed() > DRIVE_TEMP_STALE)
            {
                self.last_drives.clear();
            }
            t.drives = self.last_drives.clone();
        } else if opts.drives_prefetch {
            if let Some(w) = &self.drive_worker {
                w.kick_if_idle(&self.drives);
            }
        }
        err
    }

    fn read_cached(&mut self, opts: ScanOpts) -> (Temps, bool) {
        let mut t = Temps::default();
        let mut err = false;
        if let Some(c) = &self.cpu {
            match read_millideg_cached(c) {
                Some(temp) => {
                    t.cpu = Some(Reading {
                        temp,
                        limit: c.limit,
                    });
                }
                None => err = true,
            }
        }
        #[cfg(unix)]
        {
            err |= self.read_drives(opts, &mut t);
        }
        for (dev, c) in &self.pci {
            match read_millideg_cached(c) {
                Some(temp) => t.pci.push((
                    dev.clone(),
                    Reading {
                        temp,
                        limit: c.limit,
                    },
                )),
                None => err = true,
            }
        }
        if opts.fans {
            for f in &self.fans {
                match read_u32_cached(f) {
                    Some(rpm) if rpm > 0 => t.fans.push((f.name.clone(), rpm)),
                    Some(_) => {}
                    None => err = true,
                }
            }
            t.fans.sort();
        }
        (t, err)
    }
}

#[derive(Debug, Clone, Copy)]
struct TempMask {
    labels: u16,
    max: u16,
    crit: u16,
}

fn discover_temp(
    dir: &Path,
    labels: &[&str],
    limits: &[&str],
    mask: TempMask,
) -> Option<(CachedTemp, f32)> {
    let mut n = 1usize;
    if !labels.is_empty() && mask.labels != 0 {
        let mut buf = [0u8; 64];
        for i in 1..=16 {
            if mask.labels & (1 << (i - 1)) == 0 {
                continue;
            }
            if let Some(l) = read_small(dir.join(format!("temp{i}_label")), &mut buf) {
                let l = l.trim();
                if labels.iter().any(|x| l.eq_ignore_ascii_case(x)) {
                    n = i;
                    break;
                }
            }
        }
    }
    let path = dir.join(format!("temp{n}_input"));
    #[cfg(unix)]
    let file = File::open(&path).ok().map(Arc::new);
    let cached_probe = CachedTemp {
        path,
        #[cfg(unix)]
        file,
        limit: None,
    };
    let temp = read_millideg_cached(&cached_probe)?;
    let limit = limits
        .iter()
        .filter(|l| {
            let bit = 1u16 << (n - 1);
            match **l {
                "max" => mask.max & bit != 0,
                "crit" => mask.crit & bit != 0,
                _ => true,
            }
        })
        .filter_map(|l| millideg(&dir.join(format!("temp{n}_{l}"))))
        .find(|v| plausible(*v));
    Some((
        CachedTemp {
            limit,
            ..cached_probe
        },
        temp,
    ))
}

pub fn scan() -> Temps {
    read_from(Path::new("/sys/class/hwmon"))
}

pub fn read_from(root: &Path) -> Temps {
    HwmonReader::default().read_from(
        root,
        ScanOpts {
            drives: true,
            drives_sync: true,
            fans: true,
            refresh: true,
            ..Default::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, files: &[(&str, &str)]) {
        std::fs::create_dir_all(dir).unwrap();
        for (f, v) in files {
            std::fs::write(dir.join(f), format!("{v}\n")).unwrap();
        }
    }

    // Values from a Ryzen 7 9800X3D desktop with a Sabrent and a Samsung 990
    // PRO, and from a Core i7 laptop.
    #[test]
    fn reads_a_fake_tree() {
        let root = std::env::temp_dir().join(format!("rh-hwmon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hw = root.join("hwmon");
        let devs = root.join("devices");
        write(
            &hw.join("hwmon4"),
            &[
                ("name", "k10temp"),
                ("temp1_label", "Tctl"),
                ("temp1_input", "54250"),
                ("temp3_label", "Tccd1"),
                ("temp3_input", "51000"),
            ],
        );
        // The 990 PRO: Composite plus two sensors that report a 65261°C max.
        write(
            &hw.join("hwmon1"),
            &[
                ("name", "nvme"),
                ("temp1_label", "Composite"),
                ("temp1_input", "49850"),
                ("temp1_max", "81850"),
                ("temp1_crit", "84850"),
                ("temp2_label", "Sensor 1"),
                ("temp2_input", "49850"),
                ("temp2_max", "65261850"),
            ],
        );
        let ctrl = devs.join("nvme1");
        std::fs::create_dir_all(ctrl.join("nvme1n1")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&ctrl, hw.join("hwmon1/device")).unwrap();
        let t = read_from(&hw);
        assert_eq!(
            t.cpu,
            Some(Reading {
                temp: 54.25,
                limit: None
            })
        );
        #[cfg(unix)]
        assert_eq!(
            t.drives,
            vec![(
                "nvme1n1".to_string(),
                Reading {
                    temp: 49.85,
                    limit: Some(81.85)
                }
            )]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn coretemp_uses_tjmax() {
        let dir = std::env::temp_dir().join(format!("rh-coretemp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write(
            &dir,
            &[
                ("temp1_label", "Package id 0"),
                ("temp1_input", "45000"),
                ("temp1_max", "80000"),
                ("temp1_crit", "100000"),
                ("temp2_label", "Core 0"),
                ("temp2_input", "43000"),
            ],
        );
        let r = reading(&dir, &["Package id 0"], &["crit"]).unwrap();
        assert_eq!((r.temp, r.limit), (45.0, Some(100.0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn amd_limits() {
        assert_eq!(amd_tjmax("Ryzen 7 7800X3D"), Some(89.0));
        assert_eq!(amd_tjmax("Ryzen 9 5950X"), Some(90.0));
        assert_eq!(amd_tjmax("Ryzen 9 5900XT"), Some(90.0));
        assert_eq!(amd_tjmax("Ryzen 7 5800XT"), Some(90.0));
        assert_eq!(amd_tjmax("Ryzen 7 9800X3D"), None);
        assert_eq!(amd_tjmax("Core i7-12700K"), None);
    }

    #[test]
    fn spinning_fans_only() {
        // Laid out the way nct6775 reports a desktop board: unlabeled RPM
        // inputs, with 0 on the empty headers.
        let dir = std::env::temp_dir().join(format!("rh-fans-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write(
            &dir,
            &[
                ("fan1_input", "0"),
                ("fan2_input", "1084"),
                ("fan3_input", "742"),
                ("fan3_label", "Pump"),
            ],
        );
        assert_eq!(
            fans(&dir, "nct6798"),
            vec![
                ("nct6798 fan2".to_string(), 1084),
                ("Pump".to_string(), 742)
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn drive_temps_never_stale_or_backwards_across_discover() {
        let root = std::env::temp_dir().join(format!("rh-hwmon-mono-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hw = root.join("hwmon");
        let h0 = hw.join("hwmon0");
        let ctrl = root.join("devices/nvme0");
        std::fs::create_dir_all(ctrl.join("nvme0n1")).unwrap();
        let temp_file = h0.join("temp1_input");
        write(
            &h0,
            &[
                ("name", "nvme"),
                ("temp1_label", "Composite"),
                ("temp1_input", "10000"),
                ("temp1_max", "75000"),
            ],
        );
        std::os::unix::fs::symlink(&ctrl, h0.join("device")).unwrap();
        let mut r = HwmonReader::default();
        let mut seen = Vec::new();
        for (i, deg) in [10u32, 20, 30, 40, 50, 60].into_iter().enumerate() {
            std::fs::write(&temp_file, format!("{}", deg * 1000)).unwrap();
            let t = r.read_from(
                &hw,
                ScanOpts {
                    drives: true,
                    drives_sync: true,
                    refresh: i % 2 == 0 && i > 0,
                    ..Default::default()
                },
            );
            seen.push(t.drives[0].1.temp);
        }
        assert_eq!(seen, vec![10.0, 20.0, 30.0, 40.0, 50.0, 60.0]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A drive busy with its own work can hold a sysfs read for seconds. It
    /// once froze the whole sample; now it only goes without a reading.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_drive_that_hangs_does_not_hold_up_the_sample() {
        let root = std::env::temp_dir().join(format!("rh-hwmon-hang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hw = root.join("hwmon");
        let ctrl = root.join("devices/nvme0");
        std::fs::create_dir_all(ctrl.join("nvme0n1")).unwrap();
        write(&hw.join("hwmon0"), &[("name", "nvme")]);
        write(
            &hw.join("hwmon1"),
            &[("name", "k10temp"), ("temp1_input", "50000")],
        );
        std::os::unix::fs::symlink(&ctrl, hw.join("hwmon0/device")).unwrap();
        // Opening a pipe nobody writes to blocks, like the drive does.
        let pipe = hw.join("hwmon0/temp1_input");
        let c = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let mut r = HwmonReader::default();
        let t0 = Instant::now();
        for refresh in [false, true, false] {
            let t = r.read_from(
                &hw,
                ScanOpts {
                    drives: true,
                    drives_sync: true,
                    refresh,
                    ..Default::default()
                },
            );
            assert_eq!(t.cpu.map(|c| c.temp), Some(50.0));
            assert!(t.drives.is_empty());
        }
        assert!(t0.elapsed() < Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&root);
    }
}
