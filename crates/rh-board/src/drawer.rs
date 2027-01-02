//! The drawer: header with the lamp, tabs, and one page per tab.

use crate::draw::{
    key_markup, window_range, window_range_max2, Chart, ChartFmt, ChartSpec, Flow, GaugeSpec, Ink,
    Part, SharedInk, Split, Traffic,
};
use crate::widgets::{set_css_class, status, Cores, Fold, RowData, Rows, Vital};
use bar_anchor::drawer::{Close, Drawer, Opening, Options, Presence, ToggleAction};
use bar_anchor::keys::{self, Nav, NavKeys, Press};
use bar_anchor::link::Link;
use bar_anchor::motion::{stagger, Motion, Spring};
use bar_anchor::widgets::{label, Footer, Header, Notice, Status, Tabs, Tone};
use bar_anchor::Anchor;
use gtk::prelude::*;
use gtk::{gdk, glib};
use rh_core::config::{first_problem, Config};
use rh_core::model::{DiskKind, Level, Reclaim, RemoteHost, Snapshot, UpdateGroup};
use rh_core::protocol::{Event, Request};
use rh_core::{duration, human};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub enum Msg {
    /// Another app's drawer opened: close this one.
    OtherDrawerOpened,
    /// The daemon: back, an event, or gone (what is on screen is no longer
    /// news).
    Link(Link<Event>),
    /// The config changed.
    Config,
}

/// Roundhouse's own widgets; the shared look (`bar_anchor::look`) styles the
/// rest.
const APP_CSS: &str = include_str!("style.css");

const TABS: [(&str, &str); 5] = [
    ("machine", "Machine"),
    ("storage", "Storage"),
    ("network", "Network"),
    ("ports", "Ports"),
    ("updates", "Updates"),
];

struct ReasonRow {
    row: gtk::Box,
    body: gtk::Button,
    body_label: Option<gtk::Label>,
    ack_btn: gtk::Button,
    acked: Rc<Cell<bool>>,
    key: Rc<RefCell<String>>,
    tab: Rc<RefCell<String>>,
    pending_until: Rc<Cell<Option<Instant>>>,
}

struct FleetPill {
    host: Option<String>,
    button: gtk::Button,
    dot: gtk::Box,
    label: gtk::Label,
    last_label: String,
    last_dot: &'static str,
    last_sensitive: bool,
    last_tip: Option<String>,
    last_active: bool,
}

/// What the Machine tab's chart shows; a click on a vital sign picks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Metric {
    Cpu,
    CpuTemp,
    Gpu,
    Memory,
    Waiting,
    Network,
}

impl Metric {
    fn title(self) -> &'static str {
        match self {
            Metric::Cpu => "CPU",
            Metric::CpuTemp => "CPU TEMP",
            Metric::Gpu => "GPU",
            Metric::Memory => "MEMORY",
            Metric::Waiting => "WAITING",
            Metric::Network => "NETWORK",
        }
    }
}

/// How far back the chart reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Span {
    Minute,
    Hour,
    Day,
}

impl Span {
    const ALL: [Span; 3] = [Span::Minute, Span::Hour, Span::Day];

    fn secs(self) -> f64 {
        match self {
            Span::Minute => 60.0,
            Span::Hour => 3600.0,
            Span::Day => 86400.0,
        }
    }

    fn button(self) -> &'static str {
        match self {
            Span::Minute => "1m",
            Span::Hour => "1h",
            Span::Day => "24h",
        }
    }

    fn words(self) -> &'static str {
        match self {
            Span::Minute => "LAST MINUTE",
            Span::Hour => "LAST HOUR",
            Span::Day => "LAST DAY",
        }
    }

    fn axis(self) -> [&'static str; 3] {
        match self {
            Span::Minute => ["1 min ago", "30 s", "now"],
            Span::Hour => ["1 h ago", "30 min", "now"],
            Span::Day => ["24 h ago", "12 h", "now"],
        }
    }
}

/// How long a fetched hour or day serves before the chart asks again.
const TREND_FRESH: Duration = Duration::from_secs(60);

/// The vital signs at the top of the Machine tab, in their order.
struct Vitals {
    cpu: Vital,
    cpu_temp: Vital,
    gpu: Vital,
    mem: Vital,
    wait: Vital,
    net: Vital,
}

impl Vitals {
    fn each(&self) -> [(Metric, &Vital); 6] {
        [
            (Metric::Cpu, &self.cpu),
            (Metric::CpuTemp, &self.cpu_temp),
            (Metric::Gpu, &self.gpu),
            (Metric::Memory, &self.mem),
            (Metric::Waiting, &self.wait),
            (Metric::Network, &self.net),
        ]
    }
}

type ChartCacheKey = (Metric, Span, Instant, String, u32, u32);

struct MachinePage {
    root: gtk::Box,
    /// What is going on, in a sentence, while nothing is lit.
    summary: gtk::Label,
    verdict: gtk::Box,
    /// The recording session, while one is on; a click ends it.
    session_line: gtk::Button,
    reasons: gtk::Box,
    reason_rows: RefCell<HashMap<String, ReasonRow>>,
    reason_order: RefCell<Vec<String>>,
    vitals: Vitals,
    chart: Chart,
    chart_title: gtk::Label,
    metric: Cell<Metric>,
    span: Cell<Span>,
    span_buttons: Vec<(Span, gtk::ToggleButton)>,
    /// The last hour or day fetched from the daemon, and when.
    trend: RefCell<Option<(Span, Instant, rh_core::model::Trend)>>,
    chart_cache_key: RefCell<Option<ChartCacheKey>>,
    fetching: Cell<bool>,
    /// The cards that slide in when the drawer opens.
    springs: Vec<Spring>,
    cpu_card: gtk::Box,
    cpu_split: Split,
    cpu_key: gtk::Label,
    /// "2.99 OF 16 CORES".
    cpu_aside: gtk::Label,
    cores_fold: Fold,
    /// Load on each core, in the fold.
    cores: Cores,
    cpu_apps: Rows,
    mem_fold: Fold,
    apps: Rows,
    audio_fold: Fold,
    audio: Rows,
    fans_fold: Fold,
    fans: Rows,
    boot_fold: Fold,
    boot_rows: Rows,
    /// Programs that crashed and units killed for memory.
    damage_fold: Fold,
    damage: Rows,
}

struct StoragePage {
    root: gtk::Box,
    space_card: gtk::Box,
    space_aside: gtk::Label,
    space: Split,
    space_key: gtk::Label,
    rows: Rows,
    health_card: gtk::Box,
    health: Rows,
    reclaim_card: gtk::Box,
    reclaim_aside: Option<gtk::Label>,
    reclaim: gtk::Box,
    /// What the card's rows were built for, and whether they have buttons.
    reclaim_shown: RefCell<(Vec<Reclaim>, bool)>,
    snapshots_card: gtk::Box,
    snapshots: Rows,
}

struct PortsPage {
    root: gtk::Box,
    summary: gtk::Label,
    open_card: gtk::Box,
    open: Rows,
    address_card: gtk::Box,
    address: Rows,
    local_card: gtk::Box,
    local: Rows,
    last_ports: RefCell<Option<Vec<rh_core::model::Port>>>,
}

struct UpdatesPage {
    root: gtk::Box,
    summary: gtk::Label,
    /// The kernel and the driver: what an update ends in a reboot for.
    boot_card: gtk::Box,
    boot_aside: Option<gtk::Label>,
    boot: Rows,
    changed_fold: Fold,
    changed: Rows,
    rebuilt_fold: Fold,
    rebuilt: Rows,
    last_pending: RefCell<Option<Vec<rh_core::model::Update>>>,
    boot_dirty: Cell<bool>,
    changed_dirty: Cell<bool>,
    rebuilt_dirty: Cell<bool>,
    firmware_card: gtk::Box,
    firmware: Rows,
    news_card: gtk::Box,
    news: gtk::Box,
    news_shown: RefCell<Vec<rh_core::model::News>>,
    facts: Rows,
    /// The update run under way, or how the last one ended.
    run_card: gtk::Box,
    run_aside: Option<gtk::Label>,
    run_text: gtk::Label,
    /// Update now, after the running job, at a time; or back to the run.
    actions: gtk::Box,
    go_now: gtk::Button,
    go_after: gtk::Button,
    go_at: gtk::MenuButton,
    go_term: gtk::Button,
}

/// How a stop on the way out is doing.
#[derive(Debug, Clone, PartialEq)]
enum HopState {
    /// It answered, in this many milliseconds when timed.
    Up(Option<f32>),
    /// It never answers ping, so silence says nothing.
    Quiet,
    /// It answered before and stopped.
    Down,
    /// Nobody checks it (the internet check is off).
    Unchecked,
    /// Not known yet.
    Waiting,
}

impl HopState {
    fn of(r: &rh_core::model::Reach) -> HopState {
        match (r.ok, r.ms) {
            (true, ms) => HopState::Up(ms),
            (false, _) if !r.ever => HopState::Quiet,
            (false, _) => HopState::Down,
        }
    }

    fn class(&self) -> &'static str {
        match self {
            HopState::Up(_) => "go",
            HopState::Down => "stop",
            _ => "off",
        }
    }

    fn dot(&self) -> &'static str {
        match self {
            HopState::Up(_) => "\u{2713}",
            HopState::Down => "\u{2715}",
            HopState::Quiet => "\u{00b7}",
            HopState::Unchecked => "?",
            HopState::Waiting => "\u{2026}",
        }
    }

    fn words(&self) -> String {
        match self {
            HopState::Up(Some(ms)) => format!("{ms:.1} ms"),
            HopState::Up(None) => "up".into(),
            HopState::Down => "down".into(),
            HopState::Quiet => "no ping".into(),
            HopState::Unchecked => "not checked".into(),
            HopState::Waiting => "looking".into(),
        }
    }
}

/// The way out as a path: this machine, the router, the internet, DNS.
struct Hops {
    root: gtk::Box,
    last: RefCell<Option<[(HopState, String); 4]>>,
}

const HOPS: [&str; 4] = ["here", "router", "internet", "DNS"];

impl Hops {
    fn new() -> Hops {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        root.add_css_class("hops");
        Hops {
            root,
            last: RefCell::new(None),
        }
    }

    fn set(&self, states: [(HopState, String); 4]) {
        if self.last.borrow().as_ref() == Some(&states) {
            return;
        }
        bar_anchor::widgets::clear(&self.root);
        for (i, (name, (state, tip))) in HOPS.iter().zip(&states).enumerate() {
            if i > 0 {
                let wire = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                wire.add_css_class("wire");
                wire.add_css_class(state.class());
                wire.set_hexpand(true);
                wire.set_valign(gtk::Align::Center);
                self.root.append(&wire);
            }
            // The mark says it without color.
            let title = format!("{} {name}", state.dot());
            let (tone, dashed) = match state {
                HopState::Up(_) => (Some(Status::Go), false),
                HopState::Down => (Some(Status::Stop), false),
                _ => (Some(Status::Idle), true),
            };
            let node = bar_anchor::kit::flow_node(&title, &state.words(), tone, dashed);
            node.add_css_class("num");
            node.set_tooltip_text(Some(tip.as_str()).filter(|t| !t.is_empty()));
            self.root.append(&node);
        }
        *self.last.borrow_mut() = Some(states);
    }
}

struct NetworkPage {
    root: gtk::Box,
    links: Rows,
    hops: Hops,
    /// The route under the path, and what is left untested.
    route_line: gtk::Label,
    /// Tailscale, tunnels and the public IP.
    path: Rows,
    hosts: Rows,
    hosts_card: gtk::Box,
    /// Shows the public IP for a moment; it is hidden otherwise, so a
    /// screenshot or a shared screen does not give it away.
    ip_button: gtk::Button,
    /// Apps moving data, both ways.
    traffic: Traffic,
    /// Apps with connections that move nothing.
    idle: gtk::Label,
    /// Traffic the apps' TCP connections do not account for.
    uncounted: gtk::Label,
    conns_fold: Fold,
    /// Each app's connections off this machine.
    apps: Rows,
    /// "Show all N" under the apps, when there are more than fit.
    apps_more: gtk::Button,
}

pub struct Board {
    /// Itself, for handlers created while rendering.
    me: RefCell<std::rc::Weak<Board>>,
    /// The window, its placement and motion, and the click-outside watch.
    shell: Rc<Drawer>,
    /// The config asks for other tabs than these; exit once hidden.
    outdated: Cell<bool>,
    panel: gtk::Box,
    fleet_bar: gtk::Box,
    fleet_pills: RefCell<Vec<FleetPill>>,
    remote_badge: gtk::Label,
    snap: RefCell<Option<Snapshot>>,
    focus: RefCell<Option<String>>,
    remote_snap: RefCell<Option<Snapshot>>,
    remote_err: RefCell<Option<String>>,
    refocus: Cell<bool>,
    focus_gen: Cell<u64>,
    cfg: RefCell<Config>,
    header: Header,
    notice: Notice,
    tabs: Tabs<&'static str>,
    /// Whether `/var/lib/pacman/local` existed at startup (avoids stat on 1 s ticks).
    has_pacman: bool,
    built_tabs: Vec<&'static str>,
    tab: Cell<&'static str>,
    /// `tab`, for the thread that tells the daemon.
    shown_tab: std::sync::Arc<std::sync::Mutex<&'static str>>,
    stack: gtk::Stack,
    machine: MachinePage,
    storage: StoragePage,
    network: NetworkPage,
    ports: PortsPage,
    updates: UpdatesPage,
    footer: Footer,
    ink: SharedInk,
    last_brand: RefCell<String>,
    last_sub: RefCell<String>,
    last_tone: RefCell<(Status, String)>,
    last_notice: RefCell<Option<(String, bool)>>,
    last_footer: RefCell<Vec<(String, String)>>,
    last_badge: RefCell<String>,
    last_font: RefCell<Option<String>>,
    last_geom: Cell<(f64, f64, f64)>,
    /// The public IP is showing.
    ip_shown: Cell<bool>,
    /// The Network tab lists every app, not just the busiest.
    apps_all: Cell<bool>,
    /// Counts reveals, so only the latest one's timer hides it again.
    ip_reveals: Cell<u32>,
}

/// How long a revealed public IP stays on screen.
const IP_SHOWN_FOR: std::time::Duration = std::time::Duration::from_secs(15);

/// The tab with this name, as `TABS` spells it.
fn tab_id(name: &str) -> Option<&'static str> {
    TABS.iter().map(|(id, _)| *id).find(|id| *id == name)
}

/// The tabs the config asks for, in its order.
fn tab_order(cfg: &Config, pacman: bool) -> Vec<&'static str> {
    // Updates are pacman's; elsewhere the tab would have nothing to say.
    cfg.drawer
        .tabs
        .iter()
        .filter_map(|t| tab_id(t))
        .filter(|t| *t != "updates" || pacman)
        .collect()
}

fn send_quiet(req: Request) {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<Request>> = std::sync::OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Request>();
        std::thread::spawn(move || {
            #[cfg(unix)]
            let mut client: Option<rh_core::protocol::Client> = None;
            for req in rx {
                #[cfg(unix)]
                {
                    if let Some(c) = client.as_mut() {
                        if c.request(&req).is_ok() {
                            continue;
                        }
                        client = None;
                    }
                    if let Ok(mut c) = rh_core::protocol::Client::connect() {
                        if c.request(&req).is_ok() {
                            client = Some(c);
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = rh_core::protocol::request(&req);
                }
            }
        });
        tx
    });
    let _ = tx.send(req);
}

/// Starts a program and lets it go. False when it is not there to start.
fn launch(c: &mut std::process::Command) -> bool {
    c.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(mut child) = c.spawn() else {
        return false;
    };
    // Reaped on a thread, so no zombie is left behind.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    true
}

/// Shows a directory in Freight, else in the desktop's file manager.
fn open_directory(path: &str) {
    if launch(std::process::Command::new("freight").arg("open").arg(path)) {
        return;
    }
    let file = gtk::gio::File::for_path(path);
    let _ =
        gtk::gio::AppInfo::launch_default_for_uri(&file.uri(), None::<&gtk::gio::AppLaunchContext>);
}

fn card(title: &str, aside: &str) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
    b.add_css_class("card");
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let t = label(title, &["t-label"]);
    t.set_hexpand(true);
    top.append(&t);
    top.append(&label(aside, &["t-label"]));
    b.append(&top);
    b
}

/// A card's aside label, to change it after the card is built.
fn card_aside(card: &gtk::Box) -> Option<gtk::Label> {
    card.first_child()?
        .last_child()?
        .downcast::<gtk::Label>()
        .ok()
}

/// Apps worth a mention on the CPU tile's line, in cores.
const CPU_BUSY: f32 = 0.05;

/// The busiest apps on the CPU on one line, for under its tile:
/// "plos-origins build 11.7 yields · T3code-agents 0.88". Smoothed, so it
/// reads steadily.
fn cpu_line_text(apps: &[rh_core::model::CpuApp]) -> String {
    let busy: Vec<String> = apps
        .iter()
        .filter(|a| !a.gone && a.recent >= CPU_BUSY)
        .take(3)
        .map(|a| {
            let y = if a.yields { " yields" } else { "" };
            format!("{} {}{y}", a.name, rh_core::model::cores_text(a.recent))
        })
        .collect();
    if busy.is_empty() {
        "Nothing is busy".into()
    } else {
        busy.join(" · ")
    }
}

/// Rows for the CPU by app card: cores against every thread, hatched for
/// work that yields, amber for work that waits or hits its cap.
fn cpu_rows(apps: &[rh_core::model::CpuApp], threads: usize) -> Vec<RowData> {
    apps.iter()
        .take(CPU_APPS_SHOWN)
        .map(|a| RowData {
            name: a.name.clone(),
            detail: a.describe(),
            right: rh_core::model::cores_text(a.recent),
            meter: Some(a.recent as f64 / threads.max(1) as f64),
            meter_class: if a.gone {
                ""
            } else if a.waiting.is_some() || a.capped {
                "caution"
            } else if a.yields {
                "yield"
            } else {
                ""
            },
            dim: a.gone,
            ..Default::default()
        })
        .collect()
}

/// Apps on the CPU by app card. A fixed count, so the card holds its height.
const CPU_APPS_SHOWN: usize = 5;

fn level_class(pct: f32, warn: f32, act: f32) -> &'static str {
    if pct >= act {
        "stop"
    } else if pct >= warn {
        "caution"
    } else {
        ""
    }
}

/// Who holds a port: its process, else the user it runs as.
fn port_owner(p: &rh_core::model::Port) -> String {
    match &p.process {
        Some(proc_) => proc_.clone(),
        None if p.uid == 0 => "system".into(),
        None => format!("uid {}", p.uid),
    }
}

/// Listening ports grouped by who can reach them: every interface, one
/// address, this machine only. One owner's ports in a group fold into one
/// line ("6 ports", or ":53 tcp+udp"), listed in full on hover.
fn port_groups(ports: &[rh_core::model::Port]) -> [Vec<RowData>; 3] {
    let mut out: [Vec<RowData>; 3] = [vec![], vec![], vec![]];
    let mut buckets: [Vec<(String, Vec<&rh_core::model::Port>)>; 3] = [vec![], vec![], vec![]];
    let mut idx: [HashMap<String, usize>; 3] = [HashMap::new(), HashMap::new(), HashMap::new()];
    for p in ports {
        let g = match p.exposure.as_str() {
            "all" => 0,
            "address" => 1,
            _ => 2,
        };
        let owner = port_owner(p);
        if let Some(&pos) = idx[g].get(&owner) {
            buckets[g][pos].1.push(p);
        } else {
            let pos = buckets[g].len();
            idx[g].insert(owner.clone(), pos);
            buckets[g].push((owner, vec![p]));
        }
    }
    let spell = |p: &rh_core::model::Port| {
        format!(":{}{}", p.port, if p.proto == "udp" { " udp" } else { "" })
    };
    for g in 0..3 {
        let is_address = g == 1;
        out[g].reserve(buckets[g].len());
        for (owner, held) in &buckets[g] {
            let mut numbers: Vec<u16> = held.iter().map(|p| p.port).collect();
            numbers.sort_unstable();
            numbers.dedup();
            let name = match (held.len(), numbers.len()) {
                (1, _) => spell(held[0]),
                (_, 1) => {
                    let mut protos: Vec<&str> = held.iter().map(|p| p.proto.as_str()).collect();
                    protos.sort_unstable();
                    protos.dedup();
                    format!(":{} {}", numbers[0], protos.join("+"))
                }
                (_, n) => format!("{n} ports"),
            };
            let mut cwds: Vec<&str> = held.iter().filter_map(|p| p.cwd.as_deref()).collect();
            cwds.sort_unstable();
            cwds.dedup();
            let detail = match cwds.as_slice() {
                [] => owner.clone(),
                [one] => format!("{owner} · {}", tilde(one)),
                many => format!("{owner} · {} directories", many.len()),
            };
            let right = if is_address {
                held[0].addr.clone()
            } else {
                String::new()
            };
            let tip = if held.len() > 1 {
                held.iter().map(|p| spell(p)).collect::<Vec<_>>().join(", ")
            } else {
                String::new()
            };
            out[g].push(RowData {
                name,
                detail,
                right,
                tip,
                ..Default::default()
            });
        }
    }
    out
}

/// "2 open to the network · 1 on one address · 11 on this machine only".
fn ports_summary(ports: &[rh_core::model::Port]) -> String {
    if ports.is_empty() {
        return "Nothing is listening".into();
    }
    let all = ports.iter().filter(|p| p.exposure == "all").count();
    let one = ports.iter().filter(|p| p.exposure == "address").count();
    let local = ports.len() - all - one;
    let mut parts = vec![];
    if all > 0 {
        parts.push(format!("{all} open to the network"));
    }
    if one > 0 {
        parts.push(format!("{one} on one address"));
    }
    if local > 0 {
        parts.push(format!("{local} on this machine only"));
    }
    parts.join(" · ")
}

/// Packages listed in a fold before the rest share one line.
const UPDATES_SHOWN: usize = 12;

/// One group of updates, the ones worth a look first: big jumps, then the
/// AUR's, then by name.
fn update_rows(u: &rh_core::model::Updates, group: UpdateGroup) -> Vec<RowData> {
    let mut list: Vec<&rh_core::model::Update> =
        u.pending.iter().filter(|x| x.group == group).collect();
    list.sort_by_key(|x| (!x.big, !x.aur, x.name.as_str()));
    let fits = if list.len() > UPDATES_SHOWN + 1 {
        UPDATES_SHOWN
    } else {
        list.len()
    };
    let mut rows: Vec<RowData> = list[..fits]
        .iter()
        .map(|x| RowData {
            name: x.name.clone(),
            detail: x.note(),
            right: x.change(),
            tip: format!("{} → {}", x.old, x.new),
            ..Default::default()
        })
        .collect();
    let rest = &list[fits..];
    if !rest.is_empty() {
        let names: Vec<&str> = rest.iter().map(|x| x.name.as_str()).collect();
        rows.push(RowData {
            name: format!("{} more", rest.len()),
            detail: names.join(", "),
            tip: names.join(", "),
            ..Default::default()
        });
    }
    rows
}

/// What the pending updates fix, by Debian's tracker, and whether attackers
/// use any of those bugs (CISA's list). Never "safe": only what is known.
fn security_row(sec: &rh_core::security::Checked) -> RowData {
    let row = |right: String| RowData {
        name: "Security fixes".into(),
        right,
        ..Default::default()
    };
    if sec.at <= 0.0 {
        return RowData {
            tip: "`rh updates check` looks them up in Debian's tracker and CISA's list of exploited bugs.".into(),
            ..row("not checked".into())
        };
    }
    let fixes: usize = sec.packages.iter().map(|f| f.fixes).sum();
    let mut by: Vec<&rh_core::security::Fixes> =
        sec.packages.iter().filter(|f| f.fixes > 0).collect();
    by.sort_by_key(|a| std::cmp::Reverse(a.fixes));
    let mut tip: Vec<String> = by
        .iter()
        .take(12)
        .map(|f| format!("{}: {} fixed", f.name, f.fixes))
        .collect();
    let exploited: Vec<String> = sec
        .packages
        .iter()
        .flat_map(|f| {
            f.exploited.iter().map(move |e| {
                format!(
                    "{} fixes {} ({}), exploited since {}",
                    f.name, e.cve, e.what, e.added
                )
            })
        })
        .collect();
    let behind: Vec<&rh_core::security::Fixes> = sec
        .packages
        .iter()
        .filter(|f| f.debian_behind.is_some())
        .collect();
    for f in &behind {
        if let Some(sid) = &f.debian_behind {
            tip.push(format!("Debian is behind on {} (sid {sid})", f.name));
        }
    }
    let uncertain: Vec<String> = sec
        .packages
        .iter()
        .flat_map(|f| {
            f.uncertain.iter().map(move |e| {
                format!(
                    "{} {}: Debian backported the fix (upstream version unknown)",
                    f.name, e.cve
                )
            })
        })
        .collect();
    for line in &uncertain {
        tip.push(line.clone());
    }
    if !sec.unknown.is_empty() {
        tip.push(format!(
            "No data for {}. Debian names them differently or does not ship them.",
            sec.unknown.join(", ")
        ));
    }
    if !sec.unchecked.is_empty() {
        tip.push(format!(
            "Not checked (last security check failed or stale): {}.",
            sec.unchecked.join(", ")
        ));
    }
    let mut gaps = vec![];
    if !sec.unknown.is_empty() {
        gaps.push(format!("no data for {}", sec.unknown.len()));
    }
    if !behind.is_empty() {
        gaps.push(format!("Debian behind on {}", behind.len()));
    }
    if !sec.unchecked.is_empty() {
        gaps.push(format!("{} not checked", sec.unchecked.len()));
    }
    if !uncertain.is_empty() {
        gaps.push(format!("{} uncertain", uncertain.len()));
    }
    let gap_note = gaps.join(" · ");
    if !exploited.is_empty() {
        let tip: Vec<String> = exploited.iter().cloned().chain(tip).collect();
        return RowData {
            right_class: "stop",
            detail: exploited[0].clone(),
            tip: tip.join("\n"),
            ..row(format!("{} exploited", exploited.len()))
        };
    }
    if sec.packages.is_empty() && sec.unknown.is_empty() && !sec.unchecked.is_empty() {
        return RowData {
            detail: format!("{} pending", sec.unchecked.len()),
            tip: tip.join("\n"),
            ..row("not checked".into())
        };
    }
    RowData {
        detail: gap_note,
        tip: tip.join("\n"),
        ..row(if fixes == 0 {
            "none known".into()
        } else {
            format!("{fixes}, none known exploited")
        })
    }
}

/// What else an update asks of you, and how fresh all of this is.
fn update_facts(u: &rh_core::model::Updates, now: f64) -> Vec<RowData> {
    let row = |name: &str, right: String| RowData {
        name: name.into(),
        right,
        ..Default::default()
    };
    let ago = |t: f64| format!("{} ago", duration(now - t));
    let mut out = vec![];
    if u.news.is_empty() && u.checked > 0.0 {
        out.push(row("Arch news", "none since your last update".into()));
    }
    out.push(match u.merge.len() {
        0 => row("Config files to merge", "none".into()),
        n => RowData {
            right_class: "caution",
            tip: format!("{}\nRun pacdiff to merge them.", u.merge.join("\n")),
            ..row("Config files to merge", n.to_string())
        },
    });
    if let Some(l) = &u.last {
        let things = if l.packages == 1 {
            "package"
        } else {
            "packages"
        };
        out.push(row(
            "Last update",
            format!("{}, {} {things}", ago(l.at), l.packages),
        ));
    }
    out.push(security_row(&u.security));
    if u.checked > 0.0 {
        let old = now - u.checked > rh_core::updates::OLD_AFTER;
        out.push(RowData {
            right_class: if old || !u.errors.is_empty() {
                "caution"
            } else {
                ""
            },
            detail: u.errors.first().cloned().unwrap_or_default(),
            tip: u.errors.join("\n"),
            ..row("Last check", ago(u.checked))
        });
    }
    out
}

/// Firmware waiting to be installed.
fn firmware_rows(u: &rh_core::model::Updates) -> Vec<RowData> {
    u.firmware
        .iter()
        .map(|f| {
            let mut tip = String::from("`fwupdmgr update` installs it");
            if f.reboot {
                tip.push_str(", and it ends in a reboot");
            }
            tip.push('.');
            if !f.urgency.is_empty() {
                tip.push_str(&format!(" Its vendor calls it {} urgency.", f.urgency));
            }
            RowData {
                name: f.device.clone(),
                detail: f.summary.clone(),
                right: format!("{} → {}", f.old, f.new),
                right_class: if matches!(f.urgency.as_str(), "high" | "critical") {
                    "caution"
                } else {
                    ""
                },
                tip,
                ..Default::default()
            }
        })
        .collect()
}

/// Programs that crashed in the last day, and units killed for memory.
fn damage_rows(s: &Snapshot) -> Vec<RowData> {
    let ago = |at: f64| format!("{} ago", duration((s.now - at).max(0.0)));
    let times = |n: u64| {
        if n > 1 {
            format!(" · {n} times")
        } else {
            String::new()
        }
    };
    let h = &s.machine.health;
    let kills = h.oomd.iter().map(|k| RowData {
        name: k.unit.clone(),
        detail: format!("killed by systemd-oomd{}", times(k.times)),
        right: ago(k.at),
        right_class: "caution",
        tip: format!(
            "Memory ran short, so systemd-oomd killed it. `journalctl {}-u {}` has the rest.",
            if k.user { "--user " } else { "" },
            k.unit
        ),
        ..Default::default()
    });
    let crashes = h.crashes.iter().map(|c| RowData {
        name: c.name().to_string(),
        detail: format!("{}{}", c.signal_name(), times(c.times)),
        right: ago(c.at),
        right_class: "caution",
        tip: format!(
            "{}\n`coredumpctl info {}` shows where it crashed.",
            tilde(&c.exe),
            c.pid
        ),
        ..Default::default()
    });
    kills.chain(crashes).collect()
}

/// What each drive says about its own health: a verdict, then the numbers
/// it gave.
fn drive_health_rows(s: &Snapshot) -> Vec<RowData> {
    let mut rows = vec![];
    for d in &s.machine.health.smart {
        let worn = d.wear.is_some_and(|w| w >= rh_core::lamp::DRIVE_WORN);
        let hurt = d.media_errors.is_some_and(|n| n > 0);
        let (right, right_class) = if d.dead {
            ("not answering", "stop")
        } else if d.failing {
            ("failing", "stop")
        } else if d.at == 0.0 {
            ("not read yet", "")
        } else if worn {
            ("worn out", "caution")
        } else if hurt {
            ("has errors", "caution")
        } else {
            ("healthy", "go")
        };
        let mut tip = d.sentence();
        if d.at > 0.0 {
            tip.push_str(&format!(
                ".\nRead {} ago by `rh smart check`.",
                duration((s.now - d.at).max(0.0))
            ));
        }
        if let Some(h) = d.hours {
            tip.push_str(&format!(" It has run for {h} hours."));
        }
        rows.push(RowData {
            name: d.model.clone().unwrap_or_else(|| d.name.clone()),
            detail: d.name.clone(),
            right: right.into(),
            right_class,
            head: true,
            tip: tip.clone(),
            ..Default::default()
        });
        let live = s.machine.drives.iter().find(|t| t.name == d.name);
        let mut left = vec![];
        let mut numbers = vec![];
        match d.media_errors {
            Some(1) => left.push("1 media error".to_string()),
            Some(n) => left.push(format!("{n} media errors")),
            None => {}
        }
        if let Some(t) = live.map(|t| t.temp).or(d.temp) {
            left.push(format!("{t:.0}°C"));
        }
        if let Some(w) = d.wear {
            numbers.push(format!("{w:.0}% worn"));
        }
        if let Some(sp) = d.spare {
            numbers.push(format!("{sp:.0}% spare"));
        }
        // Some drives give a verdict and nothing else.
        if d.at == 0.0 || (left.is_empty() && numbers.is_empty()) {
            continue;
        }
        rows.push(RowData {
            name: left.join(" · "),
            right: numbers.join(" · "),
            tip,
            ..Default::default()
        });
    }
    rows
}

/// Snapper's snapshots, the boot partition their entries fill, and the
/// service that writes those entries.
fn snapshot_rows(s: &Snapshot) -> Vec<RowData> {
    let Some(sn) = &s.snapshots else {
        return vec![];
    };
    let mut rows: Vec<RowData> = sn
        .configs
        .iter()
        .map(|c| {
            let newest = c.newest.map(|t| duration((s.now - t).max(0.0)));
            RowData {
                name: c.name.clone(),
                detail: c.subvolume.clone(),
                right: match (c.count, &newest) {
                    (None, _) => "not readable".into(),
                    (Some(1), Some(t)) => format!("1 snapshot · {t} old"),
                    (Some(n), Some(t)) => format!("{n} snapshots · newest {t} old"),
                    (Some(n), None) => format!("{n} snapshots"),
                },
                tip: match c.count {
                    None => format!(
                        "Only root may read these. `sudo snapper -c {} set-config ALLOW_USERS=YOU SYNC_ACL=yes` lets you.",
                        c.name
                    ),
                    Some(_) => String::new(),
                },
                ..Default::default()
            }
        })
        .collect();
    let Some(l) = &sn.limine else {
        return rows;
    };
    // Sized apart from the disks above, where `storage.hide` may leave it
    // out.
    if l.total > 0 {
        let pct = (l.used as f64 / l.total as f64 * 100.0) as f32;
        let over = pct >= l.limit;
        rows.push(RowData {
            name: l.boot.clone(),
            detail: format!("limit {:.0}%", l.limit),
            right: format!("{} of {} · {pct:.0}%", human(l.used), human(l.total)),
            right_class: if over { "caution" } else { "" },
            gauge: Some(GaugeSpec {
                min: 0.0,
                max: 100.0,
                now: pct,
                warn: Some(l.limit),
                fill: true,
                tone: if over { "caution" } else { "" },
                ..Default::default()
            }),
            tip: format!(
                "Past {:.0}% full, limine-snapper-sync drops old snapshots from the boot menu.",
                l.limit
            ),
            ..Default::default()
        });
    }
    let (right, right_class, tip) = match (l.state.as_str(), l.plugin) {
        ("failed", _) => (
            "failed",
            "stop",
            "New snapshots do not reach the boot menu. `systemctl status limine-snapper-sync` says why.",
        ),
        ("active" | "activating" | "reloading", _) => {
            ("watching", "", "It puts each new snapshot in the boot menu.")
        }
        (_, true) => (
            "runs after each snapshot",
            "",
            "Its service is not running, and need not: Snapper starts it for each snapshot.",
        ),
        ("", _) => ("unknown", "", "systemd did not answer."),
        _ => (
            "not running",
            "caution",
            "New snapshots do not reach the boot menu.",
        ),
    };
    rows.push(RowData {
        name: "limine-snapper-sync".into(),
        right: right.into(),
        right_class,
        tip: tip.into(),
        ..Default::default()
    });
    rows
}

/// The rate an app moves, both ways.
fn both_ways(down: f64, up: f64, units: &str) -> String {
    let rate = |b: f64| rh_core::collect::net::rate_in(b, units);
    format!("↓ {} ↑ {}", rate(down), rate(up))
}

/// Apps whose smoothed rate is worth a mention.
const BUSY: f64 = 1000.0;

/// Apps listed on the Network tab before "Show all".
const APPS_SHOWN: usize = 8;

/// The busiest apps on one line, for under the Machine tab's network tile:
/// "Chrome 2.1 MB/s · Curl 800 kB/s". Smoothed, so it reads steadily.
fn talkers_text(apps: &[rh_core::model::NetApp], units: &str) -> String {
    let busy: Vec<String> = apps
        .iter()
        .filter(|a| a.recent >= BUSY)
        .take(3)
        .map(|a| {
            format!(
                "{} {}",
                a.name,
                rh_core::collect::net::rate_in(a.recent, units)
            )
        })
        .collect();
    if busy.is_empty() {
        "No app is moving data".into()
    } else {
        busy.join(" · ")
    }
}

/// Every app with connections off this machine, busiest first by its
/// smoothed rate, at most `limit`. An app moving data shows its rate, one
/// that is idle its connections, and one whose connections just closed
/// stays a few seconds as a dimmed shadow.
fn app_rows(s: &Snapshot, units: &str, limit: usize) -> Vec<RowData> {
    let mut rows: Vec<RowData> = s
        .net_apps
        .iter()
        .take(limit)
        .map(|a| {
            let (detail, right) = if a.gone {
                ("closed".to_string(), String::new())
            } else if a.down + a.up >= BUSY {
                (a.peers_text(2), both_ways(a.down, a.up, units))
            } else {
                (a.peers_text(2), a.counts())
            };
            RowData {
                name: a.name.clone(),
                detail,
                right,
                dim: a.gone,
                ..Default::default()
            }
        })
        .collect();
    if rows.is_empty() {
        rows.push(RowData {
            name: "No connections off this machine".into(),
            ..Default::default()
        });
    }
    rows
}

/// When the interfaces carried much more than the apps' TCP connections
/// account for, how much: that is UDP (QUIC) or connections that came and
/// went between samples.
fn uncounted_text(s: &Snapshot, units: &str) -> Option<String> {
    let n = &s.machine.network;
    let (down, up) = s
        .net_apps
        .iter()
        .fold((0.0, 0.0), |(d, u), a| (d + a.down, u + a.up));
    let wire = n.down + n.up;
    let missing = wire - (down + up);
    (missing > 100_000.0 && missing > wire * 0.25).then(|| {
        format!(
            "Not counted: {} (UDP and QUIC, or connections that closed)",
            both_ways((n.down - down).max(0.0), (n.up - up).max(0.0), units)
        )
    })
}

/// Apps moving data, for the traffic chart: busiest first by smoothed rate.
fn flows(s: &Snapshot, units: &str) -> Vec<Flow> {
    let rate = |b: f64| rh_core::collect::net::rate_in(b, units);
    s.net_apps
        .iter()
        .filter(|a| a.recent >= BUSY)
        .take(APPS_SHOWN)
        .map(|a| Flow {
            name: a.name.clone(),
            down: a.down,
            up: a.up,
            down_text: if a.down + a.up < 1.0 {
                "paused".into()
            } else {
                rate(a.down)
            },
            up_text: if a.down + a.up < 1.0 {
                String::new()
            } else {
                rate(a.up)
            },
            gone: a.gone,
        })
        .collect()
}

/// Apps with connections open that move nothing: "Idle: Slack 1 TCP · …".
fn idle_text(s: &Snapshot) -> String {
    let idle: Vec<String> = s
        .net_apps
        .iter()
        .filter(|a| !a.gone && a.recent < BUSY)
        .map(|a| format!("{} {}", a.name, a.counts()))
        .collect();
    if idle.is_empty() {
        String::new()
    } else {
        format!("Connected, idle: {}", idle.join(" · "))
    }
}

/// Each stop on the way out and how it is doing, with what hovering says.
fn hop_states(n: &rh_core::model::Network) -> [(HopState, String); 4] {
    let any_up = n.links.iter().any(|l| l.up);
    let here = if any_up || n.links.is_empty() {
        HopState::Up(None)
    } else {
        HopState::Down
    };
    let reach = |r: &Option<rh_core::model::Reach>, off: HopState| match r {
        Some(r) => (HopState::of(r), r.target.clone()),
        None => (off, String::new()),
    };
    let router = match (&n.route, &n.gateway) {
        (None, _) if n.probed => (HopState::Down, "No default route: nothing can leave".into()),
        (_, g) => reach(g, HopState::Waiting),
    };
    let off = if n.probed {
        HopState::Unchecked
    } else {
        HopState::Waiting
    };
    let unchecked_tip = "Off by default because it contacts the internet. To ping an outside \
                         address and test DNS, set internet_check = true under [network] in \
                         config.toml.";
    let (internet, mut it) = reach(&n.internet, off.clone());
    let (dns, mut dt) = reach(&n.dns, off);
    if n.internet.is_none() {
        it = unchecked_tip.into();
    }
    if n.dns.is_none() {
        dt = unchecked_tip.into();
    }
    [
        (here, "This machine".into()),
        router,
        (internet, it),
        (dns, dt),
    ]
}

/// The line under the path: the route, and what is left untested.
fn route_text(n: &rh_core::model::Network) -> String {
    let mut s = match &n.route {
        Some(r) => format!("{} · {}", r.text(), r.families()),
        None if n.probed => "No default route: nothing can leave".into(),
        None => "Looking for the way out".into(),
    };
    if n.probed && n.internet.is_none() {
        s.push_str(" · untested past the router");
    }
    s
}

/// What else carries traffic out: Tailscale, tunnels, and the public IP.
/// `show_ip` reveals the public address; otherwise it reads "hidden".
fn path_rows(n: &rh_core::model::Network, show_ip: bool, units: &str) -> Vec<RowData> {
    let mut rows = vec![];
    if let Some(t) = &n.tailscale {
        rows.push(RowData {
            name: "Tailscale".into(),
            detail: match t.ips.first() {
                Some(ip) => format!("{} · {ip}", t.state),
                None => t.state.clone(),
            },
            right: format!("{} of {} peers online", t.peers_online, t.peers),
            right_class: match t.state.as_str() {
                "Running" if t.online => "go",
                "NeedsLogin" => "caution",
                _ => "",
            },
            ..Default::default()
        });
    }
    for t in &n.tunnels {
        // Tailscale's interface is already the row above.
        if t.kind == "Tailscale" && n.tailscale.is_some() {
            continue;
        }
        rows.push(RowData {
            name: t.name.clone(),
            detail: t.text(),
            right: match (t.up, t.idle()) {
                (false, _) => "down".into(),
                (true, true) => "idle".into(),
                (true, false) => both_ways(t.down, t.up_rate, units),
            },
            right_class: if t.up { "" } else { "caution" },
            ..Default::default()
        });
    }
    if n.public_ip.is_some() || n.public_ipv6.is_some() {
        let ips: Vec<&str> = [&n.public_ip, &n.public_ipv6]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        rows.push(RowData {
            name: "Public IP".into(),
            detail: if show_ip {
                ips.join(" · ")
            } else {
                "hidden".into()
            },
            right: match n.nat_keeps_port {
                Some(true) => "NAT keeps ports".into(),
                Some(false) => "NAT changes ports per peer".into(),
                None => String::new(),
            },
            ..Default::default()
        });
    }
    rows
}

/// "48 kHz", "44.1 kHz".
fn khz(rate: u32) -> String {
    let k = rate as f32 / 1000.0;
    if k.fract() == 0.0 {
        format!("{k:.0} kHz")
    } else {
        format!("{k:.1} kHz")
    }
}

/// The audio card: PipeWire's graph, each running stream, and MIDI devices.
fn audio_rows(a: &rh_core::model::Audio) -> Vec<RowData> {
    let mut rows = vec![];
    if let Some(g) = &a.graph {
        let mut right = format!(
            "{} @ {} · {:.1} ms · DSP {:.0}%",
            g.quantum,
            khz(g.rate),
            g.latency_ms(),
            g.load
        );
        let mut class = "";
        if g.xruns_minute > 0 {
            right.push_str(&format!(" · {} dropouts/min", g.xruns_minute));
            class = "caution";
        }
        rows.push(RowData {
            name: "PipeWire".into(),
            detail: g.driver.clone(),
            right,
            right_class: class,
            head: true,
            ..Default::default()
        });
    }
    for s in &a.streams {
        let what = if s.capture { "recording" } else { "playing" };
        let detail = match &s.owner {
            Some(o) => format!("{what} · {o}"),
            None => what.to_string(),
        };
        let mut right = vec![];
        if let Some(r) = s.rate {
            right.push(khz(r));
        }
        if !s.format.is_empty() {
            right.push(s.format.clone());
        }
        if let Some(c) = s.channels {
            right.push(format!("{c} ch"));
        }
        if let Some(l) = s.latency_ms {
            right.push(format!("{l:.1} ms"));
        }
        rows.push(RowData {
            name: s.card.clone(),
            detail,
            right: right.join(" · "),
            ..Default::default()
        });
    }
    if !a.midi.is_empty() {
        rows.push(RowData {
            name: "MIDI".into(),
            detail: a.midi.join(", "),
            ..Default::default()
        });
    }
    rows
}

/// The Machine tab's first line while nothing is lit: what is going on,
/// in words. "Calm. Nothing is waiting on CPU, memory or disk. Busiest is
/// Godot, 2.4 of 16 cores, and it yields to you."
fn summary_text(s: &Snapshot) -> String {
    if s.lamp.blind {
        return "Roundhouse cannot read this machine's vital signs here.".into();
    }
    let mut out = vec!["Calm.".to_string()];
    match s.machine.pressure.worst() {
        Some((_, v)) if v < 1.0 => out.push("Nothing is waiting on CPU, memory or disk.".into()),
        Some((what, v)) => {
            let what = if what == "cpu" { "the CPU" } else { what };
            out.push(format!("Work waits on {what} {v:.0}% of the time."));
        }
        None => {}
    }
    let threads = s.machine.cpu.threads.max(1);
    match s.cpu_apps.iter().find(|a| !a.gone) {
        Some(a) if a.recent >= 0.5 => {
            let how = if a.capped {
                ", held to its cap"
            } else if a.waiting.is_some() {
                ", and it is waiting for a turn"
            } else if a.yields {
                ", and it yields to you"
            } else {
                ""
            };
            out.push(format!(
                "Busiest is {}, {} of {threads} cores{how}.",
                a.name,
                rh_core::model::cores_text(a.recent)
            ));
        }
        Some(_) => out.push("Nothing is busy.".into()),
        None => {}
    }
    out.join(" ")
}

/// A network rate's scale: the links' speed when known, in bytes a second.
fn link_capacity(n: &rh_core::model::Network) -> Option<f64> {
    let total: u64 = n
        .links
        .iter()
        .filter(|l| l.up && n.interfaces.contains(&l.name))
        .filter_map(|l| l.speed.map(u64::from))
        .sum();
    (total > 0).then_some(total as f64 * 1_000_000.0 / 8.0)
}

/// The busier direction at each sample, for the network gauge and chart.
fn busier(down: &[f32], up: &[f32]) -> Vec<f32> {
    let n = down.len().min(up.len());
    down[down.len() - n..]
        .iter()
        .zip(&up[up.len() - n..])
        .map(|(d, u)| d.max(*u))
        .collect()
}

fn tilde(p: &str) -> String {
    static HOME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let h = HOME.get_or_init(|| rh_core::paths::home().to_string_lossy().into_owned());
    match p.strip_prefix(h.as_str()) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => p.to_string(),
    }
}

fn vital_tooltip(
    metric: Metric,
    s: &Snapshot,
    lamp: &rh_core::config::LampConfig,
    units: &str,
) -> Option<String> {
    let m = &s.machine;
    let body = match metric {
        Metric::Cpu => format!(
            "{}, {} threads. The band is the last minute's low and high.",
            m.cpu.model, m.cpu.threads
        ),
        Metric::CpuTemp => {
            m.cpu.temp?;
            let cpu_limit = lamp.cpu_temp(m.cpu.temp_limit);
            format!(
                "Yellow from {:.0}°C, where the lamp gives a heads-up; the CPU throttles at {:.0}°C.",
                cpu_limit.warn, cpu_limit.act
            )
        }
        Metric::Gpu => {
            let g = m.gpus.first()?;
            let limit = lamp.gpu_temp(g.temp_limit);
            format!(
                "Busy and video memory. Its temperature turns yellow at {:.0}°C; it slows itself at {:.0}°C.",
                limit.warn, limit.act
            )
        }
        Metric::Memory => format!(
            "In use, not counting cache the kernel can drop. Red past {:.0}% used: the lamp acts when under {:.0}% is free.",
            100.0 - lamp.mem_free_act,
            lamp.mem_free_act
        ),
        Metric::Waiting => {
            m.pressure.worst()?;
            let psi = |x: Option<rh_core::model::Psi>| {
                x.map(|p| format!("{:.1}%", p.some10))
                    .unwrap_or_else(|| "-".into())
            };
            format!(
                "Share of the last 10 s that work stalled: CPU {} · memory {} · disk {}. The lamp gives a heads-up when memory stalls {:.0}% over a minute.",
                psi(m.pressure.cpu),
                psi(m.pressure.memory),
                psi(m.pressure.io),
                lamp.mem_pressure_warn
            )
        }
        Metric::Network => {
            let cap = link_capacity(&m.network);
            let talkers = talkers_text(&s.net_apps, units);
            if cap.is_some() {
                format!("The busier direction, against the link's speed; the percentage is how full the link is. Busiest: {talkers}.")
            } else {
                format!("The busier direction, against the busiest moment of the last minute. Busiest: {talkers}.")
            }
        }
    };
    Some(format!("{body} Click to chart it."))
}

impl Board {
    pub fn new(app: &gtk::Application) -> Rc<Board> {
        let (cfg, _) = Config::load();

        // ---- header, tabs and the notice line
        let header = Header::new("Roundhouse");
        let ops_btn = gtk::Button::new();
        ops_btn.add_css_class("flat-chip");
        ops_btn.add_css_class("k-mini");
        ops_btn.add_css_class("ops-btn");
        ops_btn.set_focus_on_click(false);
        ops_btn.set_valign(gtk::Align::Center);
        ops_btn.set_tooltip_text(Some("Open Fleet Operations & Storage window (o)"));
        let ops_inner = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        ops_inner.append(&label("Ops", &[]));
        ops_inner.append(&label("o", &["key"]));
        ops_btn.set_child(Some(&ops_inner));
        header.root.append(&ops_btn);
        let has_pacman = std::path::Path::new("/var/lib/pacman/local").is_dir();
        let order = tab_order(&cfg, has_pacman);
        let items: Vec<(&'static str, &str)> = order
            .iter()
            .map(|id| {
                let title = TABS.iter().find(|(i, _)| i == id).map_or(*id, |(_, t)| *t);
                (*id, title)
            })
            .collect();
        let tabs = Tabs::new(&items, true);
        tabs.set_compact(true);
        let notice = Notice::new();

        // ---- machine page
        let summary = label("", &["summary"]);
        summary.set_wrap(true);
        summary.set_xalign(0.0);
        let verdict = gtk::Box::new(gtk::Orientation::Vertical, 2);
        verdict.add_css_class("verdict");
        let reasons = gtk::Box::new(gtk::Orientation::Vertical, 0);
        verdict.append(&reasons);
        verdict.set_visible(false);
        let session_line = gtk::Button::with_label("");
        session_line.add_css_class("line-button");
        session_line.add_css_class("session");
        if let Some(l) = session_line.child().and_downcast::<gtk::Label>() {
            l.set_xalign(0.0);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        }
        session_line.set_tooltip_text(Some("End the recording session"));
        session_line.set_visible(false);
        let ink: SharedInk = Rc::new(Cell::new(None));
        let vitals = Vitals {
            cpu: Vital::new("CPU", ink.clone()),
            cpu_temp: Vital::new("CPU temp", ink.clone()),
            gpu: Vital::new("GPU", ink.clone()),
            mem: Vital::new("Memory", ink.clone()),
            wait: Vital::new("Waiting", ink.clone()),
            net: Vital::new("Network", ink.clone()),
        };
        let vitals_card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        vitals_card.add_css_class("card");
        vitals_card.add_css_class("vitals");
        for (_, v) in vitals.each() {
            vitals_card.append(&v.root);
        }
        let chart_card = card("CPU · LAST MINUTE", "");
        let chart_head = chart_card.first_child().and_downcast::<gtk::Box>();
        let chart_title = chart_head
            .as_ref()
            .and_then(|t| t.first_child())
            .and_downcast::<gtk::Label>()
            .unwrap_or_else(|| label("", &[]));
        let seg = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        seg.add_css_class("seg");
        let mut span_buttons: Vec<(Span, gtk::ToggleButton)> = vec![];
        for span in Span::ALL {
            let b = gtk::ToggleButton::with_label(span.button());
            if let Some((_, first)) = span_buttons.first() {
                b.set_group(Some(first));
            }
            b.set_active(span == Span::Minute);
            seg.append(&b);
            span_buttons.push((span, b));
        }
        if let Some(h) = &chart_head {
            h.append(&seg);
        }
        let chart = Chart::new(ink.clone());
        chart_card.append(&chart.area);
        let cpu_card = card("CPU BY APP", "CORES");
        let cpu_aside = card_aside(&cpu_card).unwrap_or_else(|| label("", &[]));
        let cpu_split = Split::new(14, ink.clone());
        cpu_split
            .area
            .set_tooltip_text(Some("Each app's share of every core. Hatched: work at idle weight or nice, which yields to you."));
        let cpu_key = label("", &["key"]);
        cpu_key.set_wrap(true);
        cpu_key.set_xalign(0.0);
        cpu_card.append(&cpu_split.area);
        cpu_card.append(&cpu_key);
        cpu_card.set_visible(false);
        let cores_fold = Fold::new("Cores and apps");
        let cores = Cores::new();
        let cpu_apps = Rows::new(ink.clone());
        cores_fold.body.append(&cores.area);
        cores_fold.body.append(&cpu_apps.root);
        let mem_fold = Fold::new("Memory by app");
        let apps = Rows::new(ink.clone());
        mem_fold.body.append(&apps.root);
        let audio_fold = Fold::new("Audio");
        let audio = Rows::new(ink.clone());
        audio_fold.body.append(&audio.root);
        let fans_fold = Fold::new("Fans");
        let fans = Rows::new(ink.clone());
        fans_fold.body.append(&fans.root);
        let boot_fold = Fold::new("Session boot");
        let boot_rows = Rows::new(ink.clone());
        boot_fold.body.append(&boot_rows.root);
        let damage_fold = Fold::new("Crashes and kills");
        let damage = Rows::new(ink.clone());
        damage_fold.body.append(&damage.root);
        let mroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        mroot.append(&summary);
        mroot.append(&verdict);
        mroot.append(&session_line);
        let mut springs = vec![];
        for w in [
            vitals_card.upcast_ref::<gtk::Widget>(),
            chart_card.upcast_ref(),
            cpu_card.upcast_ref(),
        ] {
            let s = Spring::new(w, Motion::ROW);
            mroot.append(&s);
            springs.push(s);
        }
        let folds = gtk::Box::new(gtk::Orientation::Vertical, 6);
        for f in [
            &damage_fold,
            &cores_fold,
            &mem_fold,
            &audio_fold,
            &fans_fold,
            &boot_fold,
        ] {
            folds.append(&f.root);
        }
        let s = Spring::new(&folds, Motion::ROW);
        mroot.append(&s);
        springs.push(s);
        let machine = MachinePage {
            root: mroot,
            summary,
            verdict,
            session_line,
            reasons,
            reason_rows: RefCell::new(HashMap::new()),
            reason_order: RefCell::new(Vec::new()),
            vitals,
            chart,
            chart_title,
            metric: Cell::new(Metric::CpuTemp),
            span: Cell::new(Span::Minute),
            span_buttons,
            trend: RefCell::new(None),
            chart_cache_key: RefCell::new(None),
            fetching: Cell::new(false),
            springs,
            cpu_card,
            cpu_split,
            cpu_key,
            cpu_aside,
            cores_fold,
            cores,
            cpu_apps,
            mem_fold,
            apps,
            audio_fold,
            audio,
            fans_fold,
            fans,
            boot_fold,
            boot_rows,
            damage_fold,
            damage,
        };

        // ---- storage page
        let space_card = card("LOCAL SPACE", "");
        let space_aside = card_aside(&space_card).unwrap_or_else(|| label("", &[]));
        let space = Split::new(16, ink.clone());
        space
            .area
            .set_tooltip_text(Some("What each local disk holds, out of all local space"));
        let space_key = label("", &["key"]);
        space_key.set_wrap(true);
        space_key.set_xalign(0.0);
        space_card.append(&space.area);
        space_card.append(&space_key);
        let srows = Rows::new(ink.clone());
        let scard = card("DISKS AND SHARES", "");
        scard.append(&srows.root);
        let sroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        sroot.append(&space_card);
        sroot.append(&scard);
        let health_card = card("DRIVE HEALTH", "");
        let health = Rows::new(ink.clone());
        health_card.append(&health.root);
        let reclaim_card = card("RECLAIMABLE SPACE", "");
        let reclaim = gtk::Box::new(gtk::Orientation::Vertical, 0);
        reclaim_card.append(&reclaim);
        let snapshots_card = card("SNAPSHOTS AND BOOT", "");
        let snapshots = Rows::new(ink.clone());
        snapshots_card.append(&snapshots.root);
        for c in [&health_card, &reclaim_card, &snapshots_card] {
            c.set_visible(false);
            sroot.append(c);
        }
        let storage = StoragePage {
            root: sroot,
            space_card,
            space_aside,
            space,
            space_key,
            rows: srows,
            health_card,
            health,
            reclaim_aside: card_aside(&reclaim_card),
            reclaim_card,
            reclaim,
            reclaim_shown: RefCell::new((vec![], false)),
            snapshots_card,
            snapshots,
        };

        // ---- network page
        let lrows = Rows::new(ink.clone());
        let lcard = card("LINKS", "");
        lcard.append(&lrows.root);
        let pcard = card("WAY OUT", "");
        let hops = Hops::new();
        pcard.append(&hops.root);
        let route_line = label("", &["route-line"]);
        route_line.set_wrap(true);
        route_line.set_xalign(0.0);
        pcard.append(&route_line);
        let prows = Rows::new(ink.clone());
        pcard.append(&prows.root);
        let ip_button = gtk::Button::with_label("Show public IP");
        ip_button.add_css_class("line-button");
        ip_button.set_tooltip_text(Some("Shows it for 15 seconds"));
        ip_button.set_visible(false);
        pcard.append(&ip_button);
        let hrows = Rows::new(ink.clone());
        let hcard = card("OTHER MACHINES", "");
        hcard.append(&hrows.root);
        hcard.set_visible(false);
        // Apps last: the one card whose length changes, so it moves
        // nothing below it.
        let acard = card("APPS", "TCP · LOG SCALE");
        let traffic = Traffic::new(ink.clone());
        acard.append(&traffic.area);
        let idle = label("", &["key"]);
        idle.set_wrap(true);
        idle.set_xalign(0.0);
        acard.append(&idle);
        let uncounted = label("", &["key", "go"]);
        uncounted.set_wrap(true);
        uncounted.set_xalign(0.0);
        acard.append(&uncounted);
        let conns_fold = Fold::new("Connections");
        let arows = Rows::new(ink.clone());
        conns_fold.body.append(&arows.root);
        let apps_more = gtk::Button::with_label("");
        apps_more.add_css_class("line-button");
        apps_more.set_visible(false);
        conns_fold.body.append(&apps_more);
        let nroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        nroot.append(&hcard);
        nroot.append(&pcard);
        nroot.append(&lcard);
        nroot.append(&acard);
        nroot.append(&conns_fold.root);
        let network = NetworkPage {
            root: nroot,
            links: lrows,
            hops,
            route_line,
            path: prows,
            hosts: hrows,
            hosts_card: hcard,
            ip_button,
            traffic,
            idle,
            uncounted,
            conns_fold,
            apps: arows,
            apps_more,
        };

        // ---- ports page
        let po_summary = label("", &["summary", "plain"]);
        po_summary.set_wrap(true);
        po_summary.set_xalign(0.0);
        let group = |title: &str, aside: &str| {
            let c = card(title, aside);
            let r = Rows::new(ink.clone());
            c.append(&r.root);
            (c, r)
        };
        let (open_card, open) = group("REACHABLE FROM THE NETWORK", "EVERY INTERFACE");
        open_card.add_css_class("exposed");
        let (address_card, address) = group("ON ONE ADDRESS", "");
        let (local_card, local) = group("THIS MACHINE ONLY", "FOLDED BY APP");
        let poroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        poroot.append(&po_summary);
        poroot.append(&open_card);
        poroot.append(&address_card);
        poroot.append(&local_card);
        let ports = PortsPage {
            root: poroot,
            summary: po_summary,
            open_card,
            open,
            address_card,
            address,
            local_card,
            local,
            last_ports: RefCell::new(None),
        };

        // ---- updates page
        let u_summary = label("", &["summary"]);
        u_summary.set_wrap(true);
        u_summary.set_xalign(0.0);
        let (boot_card, boot) = group("KERNEL AND DRIVER", "");
        let (firmware_card, firmware) = group("FIRMWARE", "FWUPD");
        firmware_card.set_visible(false);
        let changed_fold = Fold::new("Apps and libraries");
        let changed = Rows::new(ink.clone());
        changed_fold.body.append(&changed.root);
        let rebuilt_fold = Fold::new("Rebuilds");
        let rebuilt = Rows::new(ink.clone());
        rebuilt_fold.body.append(&rebuilt.root);
        let news_card = card("ARCH NEWS SINCE YOUR LAST UPDATE", "");
        let news = gtk::Box::new(gtk::Orientation::Vertical, 4);
        news_card.append(&news);
        let facts_card = gtk::Box::new(gtk::Orientation::Vertical, 2);
        facts_card.add_css_class("card");
        let facts = Rows::new(ink.clone());
        facts_card.append(&facts.root);
        let uroot = gtk::Box::new(gtk::Orientation::Vertical, 8);
        uroot.append(&u_summary);
        uroot.append(&news_card);
        uroot.append(&boot_card);
        uroot.append(&firmware_card);
        uroot.append(&changed_fold.root);
        uroot.append(&rebuilt_fold.root);
        uroot.append(&facts_card);
        let run_card = card("UPDATE RUN", "");
        let run_text = label("", &[]);
        run_text.set_wrap(true);
        run_text.set_xalign(0.0);
        run_card.append(&run_text);
        uroot.append(&run_card);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.add_css_class("update-actions");
        let go_after = gtk::Button::with_label("After the job");
        let go_now = gtk::Button::with_label("Update now");
        let go_at = gtk::MenuButton::new();
        go_at.set_label("Pick a time");
        let go_term = gtk::Button::with_label("Go to terminal");
        for b in [&go_after, &go_now, &go_term] {
            b.add_css_class("line-button");
            actions.append(b);
        }
        go_at.add_css_class("line-button");
        actions.append(&go_at);
        go_after.add_css_class("primary");
        go_term.add_css_class("primary");
        go_now.set_tooltip_text(Some("Opens your update command in a terminal, watched"));
        go_term.set_tooltip_text(Some("Brings the update's terminal forward"));
        let at_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let hour = gtk::SpinButton::with_range(0.0, 23.0, 1.0);
        let minute = gtk::SpinButton::with_range(0.0, 45.0, 15.0);
        hour.set_value(3.0);
        for sb in [&hour, &minute] {
            sb.set_wrap(true);
            sb.set_orientation(gtk::Orientation::Vertical);
            // "03", not "3".
            sb.connect_output(|sb| {
                sb.set_text(&format!("{:02}", sb.value() as u32));
                gtk::glib::Propagation::Stop
            });
        }
        let at_go = gtk::Button::with_label("Update then");
        at_go.add_css_class("line-button");
        at_go.add_css_class("primary");
        at_go.set_valign(gtk::Align::Center);
        at_box.append(&hour);
        at_box.append(&label(":", &[]));
        at_box.append(&minute);
        at_box.append(&at_go);
        let pop = gtk::Popover::new();
        pop.set_child(Some(&at_box));
        go_at.set_popover(Some(&pop));
        actions.set_visible(false);
        run_card.set_visible(false);
        uroot.append(&actions);
        let updates = UpdatesPage {
            root: uroot,
            summary: u_summary,
            boot_aside: card_aside(&boot_card),
            boot_card,
            boot,
            changed_fold,
            changed,
            rebuilt_fold,
            rebuilt,
            last_pending: RefCell::new(None),
            boot_dirty: Cell::new(true),
            changed_dirty: Cell::new(true),
            rebuilt_dirty: Cell::new(true),
            firmware_card,
            firmware,
            news_card,
            news,
            news_shown: RefCell::new(vec![]),
            facts,
            run_aside: card_aside(&run_card),
            run_card,
            run_text,
            actions,
            go_now: go_now.clone(),
            go_after: go_after.clone(),
            go_at: go_at.clone(),
            go_term: go_term.clone(),
        };

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::SlideLeftRight);
        stack.set_transition_duration(220);
        stack.set_vhomogeneous(false);
        stack.set_interpolate_size(true);
        for (id, page) in [
            ("machine", &machine.root),
            ("storage", &storage.root),
            ("network", &network.root),
            ("ports", &ports.root),
            ("updates", &updates.root),
        ] {
            stack.add_named(page, Some(id));
        }
        let scroller = gtk::ScrolledWindow::new();
        scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroller.set_propagate_natural_height(true);
        scroller.set_child(Some(&stack));
        scroller.set_vexpand(true);

        let footer = Footer::new();

        let fleet_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        fleet_bar.add_css_class("fleet-strip");
        fleet_bar.set_visible(false);

        let remote_badge = label("", &["remote-badge"]);
        remote_badge.set_halign(gtk::Align::Start);
        remote_badge.set_visible(false);

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
        panel.add_css_class("panel");
        panel.append(&header.root);
        panel.append(&remote_badge);
        panel.append(&fleet_bar);
        panel.append(tabs.widget());
        panel.append(notice.widget());
        panel.append(&scroller);
        panel.append(footer.widget());

        let shell = Drawer::new(
            app,
            &panel,
            Options {
                width: cfg.drawer.width,
                max_height: cfg.drawer.max_height,
                gap: cfg.drawer.gap,
                ..Options::new("roundhouse", "Roundhouse")
            },
        );
        bar_anchor::look::install(
            shell.window(),
            "roundhouse",
            APP_CSS,
            Some(rh_core::paths::style_file()),
        );
        bar_anchor::look::set_font(cfg.theme.font.as_deref());
        // The daemon samples faster and collects more while the drawer is
        // open.
        let first = order.first().copied().unwrap_or("machine");
        let shown_tab = std::sync::Arc::new(std::sync::Mutex::new(first));
        {
            let tab = shown_tab.clone();
            shell.set_presence(Presence::new(move |visible| {
                let tab = *tab.lock().unwrap_or_else(|e| e.into_inner());
                let _ = rh_core::protocol::request(&Request::BoardVisible {
                    visible,
                    tab: Some(tab.into()),
                });
            }));
        }
        let last_font = RefCell::new(cfg.theme.font.clone());
        let last_geom = Cell::new((cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap));
        let d = Rc::new(Board {
            me: RefCell::new(std::rc::Weak::new()),
            shell,
            outdated: Cell::new(false),
            panel,
            fleet_bar,
            fleet_pills: RefCell::new(vec![]),
            remote_badge,
            snap: RefCell::new(None),
            focus: RefCell::new(None),
            remote_snap: RefCell::new(None),
            remote_err: RefCell::new(None),
            refocus: Cell::new(false),
            focus_gen: Cell::new(0),
            cfg: RefCell::new(cfg),
            header,
            notice,
            tabs,
            has_pacman,
            built_tabs: order,
            tab: Cell::new(first),
            shown_tab,
            stack,
            machine,
            storage,
            network,
            ports,
            updates,
            footer,
            ink,
            last_brand: RefCell::new("Roundhouse".into()),
            last_sub: RefCell::new(String::new()),
            last_tone: RefCell::new((Status::Idle, String::new())),
            last_notice: RefCell::new(None),
            last_footer: RefCell::new(Vec::new()),
            last_badge: RefCell::new(String::new()),
            last_font,
            last_geom,
            ip_shown: Cell::new(false),
            apps_all: Cell::new(false),
            ip_reveals: Cell::new(0),
        });

        *d.me.borrow_mut() = Rc::downgrade(&d);
        {
            let w = Rc::downgrade(&d);
            ops_btn.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.open_ops();
                }
            });
        }
        {
            let start = |w: &std::rc::Weak<Board>, args: Vec<String>| {
                let mut c = std::process::Command::new(rh_core::paths::rh());
                launch(c.arg("updates").arg("start").args(args));
                if let Some(d) = w.upgrade() {
                    d.shell.close(Close::Asked);
                }
            };
            let w = Rc::downgrade(&d);
            go_now.connect_clicked(move |_| start(&w, vec![]));
            let w = Rc::downgrade(&d);
            go_after.connect_clicked(move |_| start(&w, vec!["--after-job".into()]));
            let w = Rc::downgrade(&d);
            go_term.connect_clicked(move |_| start(&w, vec![]));
            let w = Rc::downgrade(&d);
            let pop = pop.clone();
            at_go.connect_clicked(move |_| {
                pop.popdown();
                start(
                    &w,
                    vec![
                        "--at".into(),
                        format!("{:02}:{:02}", hour.value() as u32, minute.value() as u32),
                    ],
                );
            });
        }
        {
            // What one open shows, the next starts without.
            let w = Rc::downgrade(&d);
            d.shell.on_close(move |_| {
                if let Some(d) = w.upgrade() {
                    if d.focus.borrow().is_some() {
                        // Daemon already clears focus on BoardVisible { visible: false }.
                        d.clear_focus_local();
                    }
                    d.ip_shown.set(false);
                    d.ip_reveals.set(d.ip_reveals.get().wrapping_add(1));
                    d.network.path.redact_detail("Public IP", "hidden");
                    if d.network.ip_button.label().as_deref() != Some("Show public IP") {
                        d.network.ip_button.set_label("Show public IP");
                    }
                    d.machine.reason_order.borrow_mut().clear();
                }
            });
            // Other tabs make another drawer; the daemon starts it on the
            // next click.
            let w = Rc::downgrade(&d);
            d.shell.window().connect_show(move |_| {
                if let Some(d) = w.upgrade() {
                    if d.refresh_ink() && d.shell.is_open() {
                        d.render();
                    }
                }
            });
            let w = Rc::downgrade(&d);
            d.shell.on_hidden(move || {
                if let Some(d) = w.upgrade() {
                    for s in &d.machine.springs {
                        s.settle();
                    }
                    *d.machine.chart_cache_key.borrow_mut() = None;
                    d.apps_all.set(false);
                    if d.outdated.get() {
                        d.shell.exit(0);
                    }
                }
            });
        }
        {
            let w = Rc::downgrade(&d);
            d.tabs.connect_selected(move |id| {
                if let Some(d) = w.upgrade() {
                    d.select(id);
                }
            });
        }
        {
            let w = Rc::downgrade(&d);
            d.network.ip_button.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.toggle_ip();
                }
            });
        }
        {
            let w = Rc::downgrade(&d);
            d.network.apps_more.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.apps_all.set(!d.apps_all.get());
                    d.render_network_apps();
                }
            });
        }
        for (span, b) in &d.machine.span_buttons {
            let (w, span) = (Rc::downgrade(&d), *span);
            b.connect_toggled(move |b| {
                if let Some(d) = w.upgrade() {
                    if b.is_active() {
                        d.machine.span.set(span);
                        d.render_chart_only();
                    }
                }
            });
        }
        for (metric, v) in d.machine.vitals.each() {
            let w = Rc::downgrade(&d);
            let click = gtk::GestureClick::new();
            click.connect_released(move |_, _, _, _| {
                if let Some(d) = w.upgrade() {
                    d.machine.metric.set(metric);
                    d.render_chart_only();
                }
            });
            v.root.add_controller(click);
            v.root.set_has_tooltip(true);
            let w = Rc::downgrade(&d);
            v.root.connect_query_tooltip(move |_, _, _, _, tooltip| {
                let Some(d) = w.upgrade() else {
                    return false;
                };
                let tip = d.with_active(|s, cfg, lamp, _| {
                    vital_tooltip(metric, s, lamp, &cfg.network.units)
                });
                if let Some(Some(text)) = tip {
                    tooltip.set_text(Some(&text));
                    true
                } else {
                    false
                }
            });
        }
        d.machine.session_line.connect_clicked(move |_| {
            send_quiet(Request::Session { on: Some(false) });
        });
        {
            let w = Rc::downgrade(&d);
            keys::attach(d.shell.window(), move |press| {
                let Some(d) = w.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                d.key(press)
            });
        }
        for fold in [
            &d.machine.cores_fold,
            &d.machine.mem_fold,
            &d.machine.audio_fold,
            &d.machine.fans_fold,
            &d.machine.boot_fold,
            &d.machine.damage_fold,
            &d.network.conns_fold,
            &d.updates.changed_fold,
            &d.updates.rebuilt_fold,
        ] {
            let w = Rc::downgrade(&d);
            fold.revealer.connect_reveal_child_notify(move |r| {
                if r.reveals_child() {
                    if let Some(d) = w.upgrade() {
                        d.render_active_tab();
                    }
                }
            });
        }
        d.select_quiet();
        d
    }

    pub fn open_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.shell.open_flag()
    }

    pub fn enable_idle_exit(&self, app: &gtk::Application, timeout: Duration) {
        self.shell.enable_idle_exit(app, timeout, || true);
    }

    /// Leaves on SIGTERM or SIGINT, giving the mouse binds back first.
    pub fn quit(&self, app: &gtk::Application) {
        self.shell.quit(app);
    }

    pub fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::OtherDrawerOpened => {
                self.shell.close(Close::OtherDrawer);
            }
            // The daemon was away, so it does not know the drawer is open or
            // which remote host was focused.
            Msg::Link(Link::Up) => {
                self.shell.reconnected();
                if let Some(host) = self.focus.borrow().clone() {
                    self.refocus.set(true);
                    send_quiet(Request::Focus { host: Some(host) });
                }
            }
            Msg::Link(Link::Down) => {
                *self.snap.borrow_mut() = None;
                *self.remote_snap.borrow_mut() = None;
                if self.shell.is_open() {
                    self.render();
                }
            }
            Msg::Link(Link::Event(Event::Snapshot { proto, snapshot })) => {
                if proto > rh_core::protocol::PROTO {
                    // This drawer is older than the daemon and would misread
                    // it. The daemon starts the installed one on the next
                    // click.
                    eprintln!(
                        "rh-board: the daemon speaks protocol {proto}, this drawer {}; install the matching rh-board",
                        rh_core::protocol::PROTO
                    );
                    self.shell.exit(1);
                }
                *self.snap.borrow_mut() = Some(*snapshot);
                if self.refocus.get() && self.remote_snap.borrow().is_none() {
                    let focused = self.focus.borrow().clone();
                    if let Some(h) = focused {
                        let ready = self.snap.borrow().as_ref().is_some_and(|local| {
                            local.remotes.iter().any(|r| r.name == h && r.inspectable)
                        });
                        if ready {
                            self.refocus.set(false);
                            send_quiet(Request::Focus { host: Some(h) });
                        }
                    } else {
                        self.refocus.set(false);
                    }
                }
                if self.shell.is_open() {
                    if self.focus.borrow().is_some() && self.remote_snap.borrow().is_some() {
                        if let Some(local) = self.snap.borrow().as_ref() {
                            self.update_fleet_bar(local);
                        }
                    } else {
                        self.render();
                    }
                }
            }
            Msg::Link(Link::Event(Event::RemoteSnapshot { host, snapshot })) => {
                if self.focus.borrow().as_deref() == Some(host.as_str()) {
                    self.refocus.set(false);
                    *self.remote_snap.borrow_mut() = Some(*snapshot);
                    *self.remote_err.borrow_mut() = None;
                    if self.shell.is_open() {
                        self.render();
                    }
                }
            }
            Msg::Link(Link::Event(Event::RemoteStatus {
                host,
                online,
                error,
            })) => {
                if self.focus.borrow().as_deref() == Some(host.as_str()) {
                    *self.remote_err.borrow_mut() = if online {
                        self.refocus.set(false);
                        None
                    } else {
                        Some(error.unwrap_or_else(|| "remote stream offline".into()))
                    };
                    if self.shell.is_open() {
                        self.render();
                    }
                }
            }
            Msg::Link(Link::Event(Event::Show { anchor, tab, host })) => {
                self.show(anchor, tab, host)
            }
            Msg::Link(Link::Event(Event::Toggle { anchor, tab, host })) => {
                // The tab and host are the view: toggling for another switches.
                let same_tab = tab.as_ref().is_none_or(|t| *t == self.tab.get());
                let same_host = host.is_none() || host == *self.focus.borrow();
                match self.shell.toggle(same_tab && same_host) {
                    ToggleAction::Hide => {
                        self.shell.close(Close::Asked);
                    }
                    ToggleAction::Open | ToggleAction::Switch => self.show(anchor, tab, host),
                    ToggleAction::Ignore => {}
                }
            }
            Msg::Link(Link::Event(Event::Lamp { .. } | Event::Unknown)) => {}
            Msg::Link(Link::Event(Event::Hide)) => {
                self.shell.close(Close::Asked);
            }
            // The daemon is restarting or was upgraded; it starts the new
            // drawer the next time one is asked for.
            Msg::Link(Link::Event(Event::Quit)) => self.shell.exit(0),
            Msg::Config => {
                let (cfg, err) = Config::load_over(&self.cfg.borrow());
                if *self.last_font.borrow() != cfg.theme.font {
                    bar_anchor::look::set_font(cfg.theme.font.as_deref());
                    *self.last_font.borrow_mut() = cfg.theme.font.clone();
                }
                let geom = (cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap);
                if self.last_geom.get() != geom {
                    self.shell.set_geometry(geom.0, geom.1, geom.2);
                    self.last_geom.set(geom);
                }
                // The tabs are built once: a drawer with other tabs is a new
                // drawer, which the daemon starts on the next click. Ignore
                // broken TOML mid-edit so we never flap `outdated`.
                if err.is_none() {
                    if tab_order(&cfg, self.has_pacman) != self.built_tabs {
                        self.outdated.set(true);
                        if !self.shell.is_open() {
                            self.shell.exit(0);
                        }
                    } else {
                        self.outdated.set(false);
                    }
                }
                *self.cfg.borrow_mut() = cfg;
            }
        }
    }

    /// The shared keys (Esc, Tab and Shift+Tab, 1-9), then Roundhouse's
    /// own: the arrows and h and l step through the tabs too.
    fn key(self: &Rc<Self>, press: Press) -> glib::Propagation {
        let nav = press.nav(NavKeys {
            tabs: self.tabs.count(),
            ..NavKeys::default()
        });
        let to = match nav {
            Some(Nav::Close | Nav::Back) => {
                if self.focus.borrow().is_some() {
                    self.set_focus(None);
                } else {
                    self.shell.close(Close::Escape);
                }
                return glib::Propagation::Stop;
            }
            Some(Nav::Tab(i)) => self.tabs.nth(i),
            Some(Nav::NextTab) => self.tabs.step(1),
            Some(Nav::PrevTab) => self.tabs.step(-1),
            Some(Nav::Filter) | None if !press.fresh => return glib::Propagation::Proceed,
            Some(Nav::Filter) | None => match (press.key, press.letter()) {
                (gdk::Key::Right, _) => self.tabs.step(1),
                (gdk::Key::Left, _) => self.tabs.step(-1),
                (gdk::Key::bracketright, _) => {
                    self.cycle_focus(1);
                    return glib::Propagation::Stop;
                }
                (gdk::Key::bracketleft, _) => {
                    self.cycle_focus(-1);
                    return glib::Propagation::Stop;
                }
                (_, Some('l')) if !press.shift() => self.tabs.step(1),
                (_, Some('h')) if !press.shift() => self.tabs.step(-1),
                (_, Some('o')) if !press.shift() => {
                    self.open_ops();
                    return glib::Propagation::Stop;
                }
                _ => return glib::Propagation::Proceed,
            },
        };
        if let Some(id) = to {
            self.select(id);
        }
        glib::Propagation::Stop
    }

    fn open_ops(&self) {
        let view = if self.tab.get() == "storage" {
            "storage"
        } else {
            "fleet"
        };
        let mut c = std::process::Command::new(rh_core::paths::rh());
        c.args(["open", "--view", view]);
        if let Some(host) = self.focus.borrow().as_deref() {
            c.args(["--host", host]);
        }
        launch(&mut c);
        self.shell.close(Close::Asked);
    }

    fn select_quiet(&self) {
        let tab = self.tab.get();
        self.tabs.select(tab);
        self.stack.set_visible_child_name(tab);
        let was = std::mem::replace(
            &mut *self.shown_tab.lock().unwrap_or_else(|e| e.into_inner()),
            tab,
        );
        if was != tab {
            // Says "open" again, now with this tab.
            self.shell.reconnected();
        }
    }

    fn select(self: &Rc<Self>, id: &str) {
        let Some(id) = tab_id(id).filter(|id| self.built_tabs.contains(id)) else {
            return;
        };
        if id == self.tab.get() {
            return;
        }
        self.tab.set(id);
        self.render_active_tab();
        self.select_quiet();
    }

    fn clear_focus_local(&self) {
        self.refocus.set(false);
        *self.focus.borrow_mut() = None;
        *self.remote_snap.borrow_mut() = None;
        *self.remote_err.borrow_mut() = None;
        self.machine.reason_order.borrow_mut().clear();
        *self.machine.trend.borrow_mut() = None;
        *self.machine.chart_cache_key.borrow_mut() = None;
        *self.ports.last_ports.borrow_mut() = None;
        *self.updates.last_pending.borrow_mut() = None;
        self.updates.boot_dirty.set(true);
        self.updates.changed_dirty.set(true);
        self.updates.rebuilt_dirty.set(true);
        self.machine.fetching.set(false);
        self.focus_gen.set(self.focus_gen.get().wrapping_add(1));
        set_css_class(&self.panel, "remote", false);
    }

    fn set_focus(self: &Rc<Self>, host: Option<String>) {
        if *self.focus.borrow() == host {
            return;
        }
        if host.is_none() {
            self.clear_focus_local();
        } else {
            self.refocus.set(false);
            *self.focus.borrow_mut() = host.clone();
            *self.remote_snap.borrow_mut() = None;
            *self.remote_err.borrow_mut() = None;
            self.machine.reason_order.borrow_mut().clear();
            *self.machine.trend.borrow_mut() = None;
            *self.machine.chart_cache_key.borrow_mut() = None;
            *self.ports.last_ports.borrow_mut() = None;
            *self.updates.last_pending.borrow_mut() = None;
            self.updates.boot_dirty.set(true);
            self.updates.changed_dirty.set(true);
            self.updates.rebuilt_dirty.set(true);
            self.machine.fetching.set(false);
            self.focus_gen.set(self.focus_gen.get().wrapping_add(1));
            set_css_class(&self.panel, "remote", true);
        }
        send_quiet(Request::Focus { host });
        if self.shell.is_open() {
            self.render();
        }
    }

    fn cycle_focus(self: &Rc<Self>, dir: i32) {
        let choices: Vec<Option<String>> = {
            let snap = self.snap.borrow();
            let Some(local) = snap.as_ref() else {
                return;
            };
            std::iter::once(None)
                .chain(
                    local
                        .remotes
                        .iter()
                        .filter(|h| h.inspectable)
                        .map(|h| Some(h.name.clone())),
                )
                .collect()
        };
        if choices.len() <= 1 {
            return;
        }
        let cur = self.focus.borrow().clone();
        let idx = choices.iter().position(|c| *c == cur).unwrap_or(0) as i32;
        let next = (idx + dir).rem_euclid(choices.len() as i32) as usize;
        self.set_focus(choices[next].clone());
    }

    fn show(self: &Rc<Self>, anchor: Option<Anchor>, tab: Option<String>, host: Option<String>) {
        if let Some(h) = host {
            self.set_focus(Some(h));
        }
        let opening = self.shell.open(anchor, |_| {
            if let Some(t) = tab.as_deref().and_then(tab_id) {
                if self.built_tabs.contains(&t) {
                    self.tab.set(t);
                    self.select_quiet();
                }
            }
            self.render();
        });
        if opening == Opening::Fresh && self.tab.get() == "machine" {
            for (i, t) in self.machine.springs.iter().enumerate() {
                t.play_in(stagger(i));
            }
        }
    }

    /// Shows the public IP for 15 s, or hides it now.
    fn toggle_ip(self: &Rc<Self>) {
        let shown = !self.ip_shown.get();
        self.ip_shown.set(shown);
        let n = self.ip_reveals.get().wrapping_add(1);
        self.ip_reveals.set(n);
        if shown {
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(IP_SHOWN_FOR, move || {
                if let Some(d) = w.upgrade() {
                    if d.ip_reveals.get() == n && d.shell.is_open() {
                        d.ip_shown.set(false);
                        d.render_ip_section();
                    }
                }
            });
        }
        self.render_ip_section();
    }

    /// Asks the daemon for the last hour or day, unless a fresh one is on
    /// hand or already asked for. The answer comes back on the main loop and
    /// draws the chart again.
    fn want_trend(&self, span: Span) {
        let p = &self.machine;
        let fresh = p
            .trend
            .borrow()
            .as_ref()
            .is_some_and(|(s, at, _)| *s == span && at.elapsed() < TREND_FRESH);
        if fresh || p.fetching.get() {
            return;
        }
        p.fetching.set(true);
        let gen = self.focus_gen.get();
        let host = self.focus.borrow().clone();
        let w = self.me.borrow().clone();
        glib::MainContext::default().spawn_local(async move {
            let reply = gtk::gio::spawn_blocking(move || {
                rh_core::protocol::request(&Request::Trend {
                    span: span.secs(),
                    step: None,
                    host,
                })
            })
            .await;
            let Some(d) = w.upgrade() else {
                return;
            };
            if d.focus_gen.get() != gen {
                return;
            }
            d.machine.fetching.set(false);
            if let Ok(Ok(rh_core::protocol::Reply { trend: Some(t), .. })) = reply {
                *d.machine.trend.borrow_mut() = Some((span, Instant::now(), t));
            } else {
                // An old daemon, or none: try again in a minute, not every tick.
                let t = rh_core::model::Trend::default();
                *d.machine.trend.borrow_mut() = Some((span, Instant::now(), t));
            }
            if d.shell.is_open() {
                d.render_chart_only();
            }
        });
    }

    // ------------------------------------------------------------- render

    fn update_fleet_bar(&self, local: &Snapshot) {
        if local.remotes.is_empty() {
            self.fleet_bar.set_visible(false);
            return;
        }
        self.fleet_bar.set_visible(true);
        let focus = self.focus.borrow().clone();
        let want_keys: Vec<Option<String>> = std::iter::once(None)
            .chain(local.remotes.iter().map(|h| Some(h.name.clone())))
            .collect();
        let mut pills = self.fleet_pills.borrow_mut();
        let same_shape = pills.len() == want_keys.len()
            && pills
                .iter()
                .zip(&want_keys)
                .all(|(p, k)| p.host.as_ref() == k.as_ref());
        if !same_shape {
            while let Some(child) = self.fleet_bar.first_child() {
                self.fleet_bar.remove(&child);
            }
            pills.clear();
            let me = self.me.borrow().clone();
            for key in &want_keys {
                let b = gtk::Button::new();
                b.add_css_class("fleet-pill");
                let inner = gtk::Box::new(gtk::Orientation::Horizontal, 5);
                let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                dot.add_css_class("fleet-dot");
                dot.set_valign(gtk::Align::Center);
                let lbl = label("", &[]);
                inner.append(&dot);
                inner.append(&lbl);
                b.set_child(Some(&inner));
                let target = key.clone();
                let w = me.clone();
                b.connect_clicked(move |_| {
                    if let Some(d) = w.upgrade() {
                        d.set_focus(target.clone());
                    }
                });
                self.fleet_bar.append(&b);
                pills.push(FleetPill {
                    host: key.clone(),
                    button: b,
                    dot,
                    label: lbl,
                    last_label: String::new(),
                    last_dot: "",
                    last_sensitive: true,
                    last_tip: None,
                    last_active: false,
                });
            }
        }
        let apply_dot = |pill: &mut FleetPill, cls: &'static str| {
            if pill.last_dot != cls {
                for c in ["go", "caution", "stop", "idle"] {
                    set_css_class(&pill.dot, c, c == cls);
                }
                pill.last_dot = cls;
            }
        };
        if let Some(first) = pills.first_mut() {
            if first.last_label != local.host.name {
                first.label.set_label(&local.host.name);
                first.last_label.clear();
                first.last_label.push_str(&local.host.name);
            }
            apply_dot(
                first,
                if local.lamp.blind {
                    "idle"
                } else {
                    match local.lamp.level {
                        Level::Calm => "go",
                        Level::HeadsUp => "caution",
                        Level::Act => "stop",
                    }
                },
            );
            if !first.last_sensitive {
                first.button.set_sensitive(true);
                first.last_sensitive = true;
            }
            let active = focus.is_none();
            if first.last_active != active {
                set_css_class(&first.button, "active", active);
                first.last_active = active;
            }
        }
        for (pill, h) in pills.iter_mut().skip(1).zip(&local.remotes) {
            if pill.last_label != h.name {
                pill.label.set_label(&h.name);
                pill.last_label.clear();
                pill.last_label.push_str(&h.name);
            }
            let cls = if !h.online {
                "idle"
            } else if h.blind || h.stale {
                "caution"
            } else {
                match h.level {
                    Level::Calm => "go",
                    Level::HeadsUp => "caution",
                    Level::Act => "stop",
                }
            };
            apply_dot(pill, cls);
            if pill.last_sensitive != h.inspectable {
                pill.button.set_sensitive(h.inspectable);
                pill.last_sensitive = h.inspectable;
            }
            let want_tip = if h.inspectable {
                None
            } else if !h.detail.is_empty() {
                Some(h.detail.as_str())
            } else {
                Some("Live stats unavailable")
            };
            if pill.last_tip.as_deref() != want_tip {
                pill.button.set_tooltip_text(want_tip);
                pill.last_tip = want_tip.map(String::from);
            }
            let active = focus.as_deref() == Some(h.name.as_str());
            if pill.last_active != active {
                set_css_class(&pill.button, "active", active);
                pill.last_active = active;
            }
        }
    }

    fn set_brand(&self, text: &str) {
        if self.last_brand.borrow().as_str() != text {
            self.header.brand.set_label(text);
            let mut b = self.last_brand.borrow_mut();
            b.clear();
            b.push_str(text);
        }
    }

    fn set_sub(&self, text: &str) {
        if self.last_sub.borrow().as_str() != text {
            self.header.set_sub(text);
            let mut s = self.last_sub.borrow_mut();
            s.clear();
            s.push_str(text);
        }
    }

    fn set_tone(&self, status: Status, chip: &str) {
        let same = {
            let cur = self.last_tone.borrow();
            cur.0 == status && cur.1.as_str() == chip
        };
        if !same {
            self.header.set_tone(status, chip);
            let mut cur = self.last_tone.borrow_mut();
            cur.0 = status;
            cur.1.clear();
            cur.1.push_str(chip);
        }
    }

    fn set_notice(&self, notice: Option<(&str, Tone)>) {
        let key = notice.map(|(s, t)| (s, matches!(t, Tone::Error)));
        let same = {
            let cur = self.last_notice.borrow();
            cur.as_ref().map(|(s, e)| (s.as_str(), *e)) == key
        };
        if !same {
            self.notice.set_standing(notice);
            *self.last_notice.borrow_mut() = key.map(|(s, e)| (s.to_string(), e));
        }
    }

    fn set_badge(&self, text: &str) {
        if self.last_badge.borrow().as_str() != text {
            self.remote_badge.set_label(text);
            let mut b = self.last_badge.borrow_mut();
            b.clear();
            b.push_str(text);
        }
    }

    fn set_footer_hints(&self, hints: &[(&str, &str)]) {
        let same = {
            let cur = self.last_footer.borrow();
            cur.len() == hints.len()
                && cur
                    .iter()
                    .zip(hints)
                    .all(|((ak, av), (bk, bv))| ak == bk && av == bv)
        };
        if !same {
            self.footer.set_hints(hints);
            let mut cur = self.last_footer.borrow_mut();
            cur.clear();
            cur.extend(
                hints
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
            );
        }
    }

    fn with_active<R>(
        &self,
        f: impl FnOnce(&Snapshot, &Config, &rh_core::config::LampConfig, bool) -> R,
    ) -> Option<R> {
        let local_guard = self.snap.borrow();
        let local = local_guard.as_ref()?;
        let is_remote = self.focus.borrow().is_some();
        let remote_guard = self.remote_snap.borrow();
        let cfg_guard = self.cfg.borrow();
        if is_remote {
            let rs = remote_guard.as_ref()?;
            let remote_lamp = rs
                .limits
                .as_ref()
                .map(rh_core::model::LampLimits::to_lamp_config);
            let lamp = remote_lamp.as_ref().unwrap_or(&cfg_guard.lamp);
            Some(f(rs, &cfg_guard, lamp, true))
        } else {
            Some(f(local, &cfg_guard, &cfg_guard.lamp, false))
        }
    }

    fn render_active_tab(&self) {
        let tab = self.tab.get();
        let _ = self.with_active(|s, cfg, lamp, is_remote| match tab {
            "machine" => self.render_machine(s, cfg, lamp),
            "storage" => self.render_storage(s, lamp, !is_remote),
            "network" => self.render_network(s, cfg),
            "ports" => self.render_ports(s),
            "updates" => self.render_updates(s, !is_remote),
            _ => {}
        });
    }

    fn render_chart_only(&self) {
        let _ = self.with_active(|s, cfg, lamp, _| {
            self.render_chart(s, cfg, lamp);
        });
    }

    fn render_network_apps(&self) {
        let _ = self.with_active(|s, cfg, _, _| {
            let units = &cfg.network.units;
            let n_apps = s.net_apps.len();
            if self.network.conns_fold.is_open() {
                let all = self.apps_all.get();
                let limit = if all { usize::MAX } else { APPS_SHOWN };
                self.network.apps.set(app_rows(s, units, limit));
                self.network.apps_more.set_visible(n_apps > APPS_SHOWN);
                let more = if all {
                    "Show fewer".to_string()
                } else {
                    format!("Show all {n_apps}")
                };
                if self.network.apps_more.label().as_deref() != Some(more.as_str()) {
                    self.network.apps_more.set_label(&more);
                }
            }
        });
    }

    fn render_ip_section(&self) {
        let rendered = self
            .with_active(|s, cfg, _, _| {
                let n = &s.machine.network;
                let has_ip = n.public_ip.is_some() || n.public_ipv6.is_some();
                let shown = self.ip_shown.get();
                let rows = path_rows(n, shown, &cfg.network.units);
                self.network.path.root.set_visible(!rows.is_empty());
                self.network.path.set(rows);
                self.network.ip_button.set_visible(has_ip);
                let ip_label = if shown {
                    "Hide public IP"
                } else {
                    "Show public IP"
                };
                if self.network.ip_button.label().as_deref() != Some(ip_label) {
                    self.network.ip_button.set_label(ip_label);
                }
            })
            .is_some();
        if !rendered && !self.ip_shown.get() {
            self.network.path.redact_detail("Public IP", "hidden");
            if self.network.ip_button.label().as_deref() != Some("Show public IP") {
                self.network.ip_button.set_label("Show public IP");
            }
        }
    }

    fn refresh_ink(&self) -> bool {
        fn redraw_all(w: &gtk::Widget) {
            w.queue_draw();
            let mut child = w.first_child();
            while let Some(c) = child {
                redraw_all(&c);
                child = c.next_sibling();
            }
        }
        let ink = Ink::of(&self.panel);
        if self.ink.replace(Some(ink)) != Some(ink) {
            *self.machine.chart_cache_key.borrow_mut() = None;
            redraw_all(self.panel.upcast_ref());
            true
        } else {
            false
        }
    }

    fn render(&self) {
        self.refresh_ink();
        let local_guard = self.snap.borrow();
        let Some(local) = local_guard.as_ref() else {
            self.stack.set_visible(true);
            self.fleet_bar.set_visible(false);
            self.remote_badge.set_visible(false);
            self.set_brand("ROUNDHOUSE");
            self.set_sub("waiting for the daemon");
            self.set_tone(Status::Idle, "offline");
            self.footer
                .set_text("These numbers are from before the daemon stopped");
            self.last_footer.borrow_mut().clear();
            return;
        };
        self.update_fleet_bar(local);
        let focus = self.focus.borrow().clone();
        let has_fleet = !local.remotes.is_empty();
        let remote_guard = self.remote_snap.borrow();
        let remote_err = self.remote_err.borrow().clone();
        let cfg_guard = self.cfg.borrow();
        let remote_lamp;
        let (s, lamp, is_remote) = if let Some(host_name) = focus.as_deref() {
            set_css_class(&self.panel, "remote", true);
            self.remote_badge.set_visible(true);
            let Some(rs) = remote_guard.as_ref() else {
                self.stack.set_visible(false);
                let offline = remote_err.is_some();
                self.set_badge(if offline {
                    "REMOTE · offline"
                } else {
                    "REMOTE · connecting"
                });
                self.set_brand(&host_name.to_uppercase());
                self.set_sub(remote_err.as_deref().unwrap_or("loading live snapshot..."));
                self.set_tone(Status::Idle, if offline { "offline" } else { "loading" });
                self.set_notice(remote_err.as_deref().map(|e| (e, Tone::Error)));
                let tabs = format!("1-{}", self.tabs.count());
                self.set_footer_hints(&[
                    (tabs.as_str(), "tabs"),
                    ("[ ]", "host"),
                    ("o", "ops"),
                    ("Esc", "local"),
                ]);
                return;
            };
            self.stack.set_visible(true);
            self.set_badge(if remote_err.is_some() {
                "REMOTE · offline"
            } else {
                "REMOTE · LIVE 1s"
            });
            remote_lamp = rs
                .limits
                .as_ref()
                .map(rh_core::model::LampLimits::to_lamp_config);
            let lamp = remote_lamp.as_ref().unwrap_or(&cfg_guard.lamp);
            (rs, lamp, true)
        } else {
            self.stack.set_visible(true);
            set_css_class(&self.panel, "remote", false);
            self.remote_badge.set_visible(false);
            (local, &cfg_guard.lamp, false)
        };
        if self.built_tabs.contains(&"updates") {
            let show_updates = if is_remote {
                s.updates.supported
            } else {
                s.updates.supported || self.has_pacman
            };
            self.tabs.set_visible("updates", show_updates);
            if !show_updates && self.tab.get() == "updates" {
                self.tab.set("machine");
                self.select_quiet();
            }
        }

        self.set_brand(&s.host.name.to_uppercase());
        let kernel = s.host.kernel.split('-').next().unwrap_or(&s.host.kernel);
        self.set_sub(&format!("up {} · linux {kernel}", duration(s.host.uptime)));
        let n = s.lamp.reasons.len();
        let chip = match s.lamp.level {
            _ if s.lamp.blind => "unknown".to_string(),
            Level::Calm => "calm".to_string(),
            Level::HeadsUp => format!("{n} heads-up"),
            Level::Act => "needs you".to_string(),
        };
        self.set_tone(status(s.lamp.level), &chip);
        let problem = if is_remote {
            remote_err
        } else {
            s.config_error
                .as_ref()
                .map(|e| format!("Config problem: {}", first_problem(e)))
        };
        self.set_notice(problem.as_deref().map(|p| (p, Tone::Error)));

        match self.tab.get() {
            "machine" => self.render_machine(s, &cfg_guard, lamp),
            "storage" => self.render_storage(s, lamp, !is_remote),
            "network" => self.render_network(s, &cfg_guard),
            "ports" => self.render_ports(s),
            "updates" => self.render_updates(s, !is_remote),
            _ => {}
        }
        // The keys, then what the machine runs and what goes unwatched.
        let mut about = format!(
            "{} · {}",
            if is_remote { "local" } else { "close" },
            s.host.os
        );
        if !s.lamp.unwatched.is_empty() {
            about.push_str(&format!(" · not watched: {}", s.lamp.unwatched.join(", ")));
        }
        let tabs = format!("1-{}", self.tabs.count());
        if has_fleet {
            self.set_footer_hints(&[
                (tabs.as_str(), "tabs"),
                ("[ ]", "host"),
                ("o", "ops"),
                ("Esc", about.as_str()),
            ]);
        } else {
            self.set_footer_hints(&[
                (tabs.as_str(), "tabs"),
                ("o", "ops"),
                ("Esc", about.as_str()),
            ]);
        }
    }

    fn render_machine(&self, s: &Snapshot, cfg: &Config, lamp: &rh_core::config::LampConfig) {
        let m = &s.machine;
        let p = &self.machine;

        // Verdict: the reasons behind the lamp, each one a link to its tab.
        // Rows stay in place while the drawer is open and update text in-place
        // so 1 Hz ticks never cancel an active button press or jump rows.
        let lit_keys: Vec<&str> = s.lamp.reasons.iter().map(|r| r.key.as_str()).collect();
        let acked_keys: Vec<&str> = s.lamp.acked.iter().map(|r| r.key.as_str()).collect();
        let order = stable_reason_order(&p.reason_order.borrow(), &lit_keys, &acked_keys);
        *p.reason_order.borrow_mut() = order.clone();
        let is_local = self.focus.borrow().is_none();
        {
            let mut rows = p.reason_rows.borrow_mut();
            rows.retain(|k, rr| {
                if order.iter().any(|ok| ok == k) {
                    true
                } else {
                    p.reasons.remove(&rr.row);
                    false
                }
            });
            let now = Instant::now();
            let me = self.me.borrow().clone();
            let mut prev_widget: Option<gtk::Widget> = None;
            for key in &order {
                let (r, acked) = if let Some(r) = s.lamp.reasons.iter().find(|r| &r.key == key) {
                    (r, false)
                } else if let Some(r) = s.lamp.acked.iter().find(|r| &r.key == key) {
                    (r, true)
                } else {
                    continue;
                };
                if let Some(rr) = rows.get(key) {
                    if let Some(l) = &rr.body_label {
                        if l.text() != r.text {
                            l.set_text(&r.text);
                        }
                    } else if rr.body.label().as_deref() != Some(r.text.as_str()) {
                        rr.body.set_label(&r.text);
                    }
                    *rr.key.borrow_mut() = r.key.clone();
                    *rr.tab.borrow_mut() = r.tab.clone();
                    if rr.ack_btn.is_visible() != is_local {
                        rr.ack_btn.set_visible(is_local);
                    }
                    let pending = rr.pending_until.get().is_some_and(|until| now < until);
                    if !pending {
                        if !rr.ack_btn.is_sensitive() {
                            rr.ack_btn.set_sensitive(true);
                        }
                        if rr.acked.get() != acked {
                            rr.acked.set(acked);
                            apply_ack_style(&rr.row, &rr.ack_btn, acked);
                        }
                    }
                    if rr.row.prev_sibling() != prev_widget {
                        p.reasons.reorder_child_after(&rr.row, prev_widget.as_ref());
                    }
                    prev_widget = Some(rr.row.clone().upcast());
                } else {
                    let rr = build_reason_row(me.clone(), r, acked);
                    rr.ack_btn.set_visible(is_local);
                    p.reasons.append(&rr.row);
                    if rr.row.prev_sibling() != prev_widget {
                        p.reasons.reorder_child_after(&rr.row, prev_widget.as_ref());
                    }
                    prev_widget = Some(rr.row.clone().upcast());
                    rows.insert(key.clone(), rr);
                }
            }
        }
        let vcls = if s.lamp.level == Level::Calm {
            ""
        } else {
            status(s.lamp.level).class()
        };
        for c in ["caution", "stop"] {
            set_css_class(&p.verdict, c, c == vcls);
        }
        p.verdict
            .set_visible(!s.lamp.reasons.is_empty() || !s.lamp.acked.is_empty());

        // A recording session watches for dropouts and loud fans; one click
        // ends it.
        p.session_line.set_visible(s.session.is_some());
        if let Some(x) = &s.session {
            let text = format!(
                "\u{25cf} Recording session · {}{}",
                duration(s.now - x.since),
                if s.dropouts_watched() {
                    " · watching for dropouts"
                } else {
                    " · dropouts not watched"
                }
            );
            if p.session_line.label().as_deref() != Some(text.as_str()) {
                p.session_line.set_label(&text);
            }
        }

        // The sentence, while nothing is lit.
        let calm = s.lamp.reasons.is_empty();
        p.summary.set_visible(calm);
        if calm {
            let text = summary_text(s);
            if p.summary.label() != text {
                p.summary.set_label(&text);
            }
        }

        // Vital signs: each on a gauge against its limits, with the last
        // minute's low and high. Tooltips are computed lazily on hover.
        let tone = |key: &str| match s.lamp.level_of(key) {
            Level::Calm => "",
            l => status(l).class(),
        };
        let v = &p.vitals;
        let cpu_tone = tone("cpu.throttle");
        v.cpu.set(
            "CPU",
            &match m.cpu.mhz {
                Some(mhz) => format!("{:.0}% · {:.1} GHz", m.cpu.usage, mhz / 1000.0),
                None => format!("{:.0}%", m.cpu.usage),
            },
            cpu_tone,
            GaugeSpec {
                min: 0.0,
                max: 100.0,
                now: m.cpu.usage,
                range: window_range(&m.cpu.history, &m.times),
                tone: cpu_tone,
                ..Default::default()
            },
        );
        let cpu_limit = lamp.cpu_temp(m.cpu.temp_limit);
        let cpu_temp_range = window_range(&m.cpu.temp_history, &m.times);
        let cpu_floor = |lo: Option<(f32, f32)>| 30f32.min(lo.map_or(30.0, |r| r.0 - 5.0));
        v.cpu_temp.root.set_visible(m.cpu.temp.is_some());
        if let Some(t) = m.cpu.temp {
            let tt = tone("cpu.temp");
            v.cpu_temp.set(
                "CPU temp",
                &format!("{t:.0}°C · limit {:.0}", cpu_limit.act),
                tt,
                GaugeSpec {
                    min: cpu_floor(cpu_temp_range),
                    max: cpu_limit.act.max(t),
                    now: t,
                    warn: Some(cpu_limit.warn),
                    range: cpu_temp_range,
                    tone: tt,
                    ..Default::default()
                },
            );
        }
        let gpu = m.gpus.first();
        v.gpu.root.set_visible(gpu.is_some());
        if let Some(g) = gpu {
            let gid = g.key_id();
            let gt = s
                .lamp
                .level_of(&format!("gpu:{gid}"))
                .max(s.lamp.level_of(&format!("gpu.throttle:{gid}")));
            let gt = if gt == Level::Calm {
                ""
            } else {
                status(gt).class()
            };
            let mut read = g
                .usage
                .map(|u| format!("{u:.0}%"))
                .unwrap_or_else(|| "-".into());
            if let Some(t) = g.temp {
                read.push_str(&format!(" · {t:.0}°C"));
            }
            if let (Some(u), Some(t)) = (g.vram_used, g.vram_total) {
                read.push_str(&format!(" · {} of {}", human(u), human(t)));
            }
            v.gpu.set(
                &format!("GPU · {}", g.name),
                &read,
                gt,
                GaugeSpec {
                    min: 0.0,
                    max: 100.0,
                    now: g.usage.unwrap_or(0.0),
                    range: window_range(&g.history, &m.times),
                    tone: gt,
                    ..Default::default()
                },
            );
        }
        let mem = &m.memory;
        let mt = tone("mem.free");
        let mut read = format!("{} of {}", human(mem.used()), human(mem.total));
        if mem.swap_used > 0 {
            read.push_str(&format!(" · swap {}", human(mem.swap_used)));
        }
        v.mem.set(
            "Memory",
            &read,
            mt,
            GaugeSpec {
                min: 0.0,
                max: 100.0,
                now: mem.used_pct(),
                act: Some(100.0 - lamp.mem_free_act),
                range: window_range(&mem.history, &m.times),
                tone: if mt.is_empty() { "go" } else { mt },
                ..Default::default()
            },
        );
        let worst = m.pressure.worst();
        v.wait.root.set_visible(worst.is_some());
        if let Some((what, now)) = worst {
            let wt = tone("mem.pressure");
            let range = window_range(&m.pressure.history, &m.times);
            v.wait.set(
                "Waiting",
                &if now < 1.0 {
                    "nothing waits".to_string()
                } else {
                    format!("on {what} {now:.1}%")
                },
                wt,
                GaugeSpec {
                    min: 0.0,
                    max: 25f32.max(range.map_or(0.0, |r| r.1)).max(now),
                    now,
                    // The lamp's rule is memory's; CPU and disk stalls
                    // light nothing.
                    warn: (what == "memory").then_some(lamp.mem_pressure_warn),
                    range,
                    tone: wt,
                    ..Default::default()
                },
            );
        }
        let n = &m.network;
        let units = &cfg.network.units;
        let rate = |b: f64| rh_core::collect::net::rate_in(b, units);
        let net_range = window_range_max2(&n.down_history, &n.up_history, &m.times);
        let cap = link_capacity(n);
        let busiest_now = n.down.max(n.up);
        let mut read = format!("\u{2193} {} \u{2191} {}", rate(n.down), rate(n.up));
        if let Some(c) = cap {
            read.push_str(&format!(" · {:.0}%", busiest_now / c * 100.0));
        }
        let net_max = cap
            .map(|c| c as f32)
            .unwrap_or_else(|| net_range.map_or(0.0, |r| r.1).max(100_000.0) * 1.2);
        v.net.set(
            &match n.interfaces.as_slice() {
                [] => "Network".to_string(),
                ifs => format!("Network · {}", ifs.join(" + ")),
            },
            &read,
            "",
            GaugeSpec {
                min: 0.0,
                max: net_max,
                now: busiest_now as f32,
                range: net_range,
                ..Default::default()
            },
        );

        self.render_chart(s, cfg, lamp);

        // CPU by app: one bar of every core, split by app.
        let threads = m.cpu.threads.max(1);
        let has_cpu_apps = !s.cpu_apps.is_empty();
        p.cpu_card.set_visible(has_cpu_apps);
        if has_cpu_apps {
            let live: Vec<&rh_core::model::CpuApp> = s
                .cpu_apps
                .iter()
                .filter(|a| !a.gone && a.recent >= 0.005)
                .collect();
            let total: f32 = live.iter().map(|a| a.recent).sum();
            let cpu_aside = format!("{} OF {threads} CORES", rh_core::model::cores_text(total));
            if p.cpu_aside.label() != cpu_aside {
                p.cpu_aside.set_label(&cpu_aside);
            }
            let named = 4;
            let mut parts: Vec<Part> = live
                .iter()
                .take(named)
                .enumerate()
                .map(|(i, a)| Part {
                    share: a.recent as f64 / threads as f64,
                    color: i,
                    hatched: a.yields,
                })
                .collect();
            let mut names: Vec<(String, Option<usize>)> = live
                .iter()
                .take(named)
                .enumerate()
                .map(|(i, a)| {
                    let y = if a.yields { " yields" } else { "" };
                    (
                        format!("{} {}{y}", a.name, rh_core::model::cores_text(a.recent)),
                        Some(i),
                    )
                })
                .collect();
            let rest: f32 = live.iter().skip(named).map(|a| a.recent).sum();
            if rest >= 0.005 {
                parts.push(Part {
                    share: rest as f64 / threads as f64,
                    color: named,
                    hatched: false,
                });
                names.push((
                    format!(
                        "{} more {}",
                        live.len() - named,
                        rh_core::model::cores_text(rest)
                    ),
                    Some(named),
                ));
            }
            if names.is_empty() {
                names.push(("Nothing is busy".into(), None));
            }
            p.cpu_split.set(parts);
            let ink = self.ink.get().unwrap_or_else(|| Ink::of(&p.cpu_key));
            let markup = key_markup(&ink, &names);
            if p.cpu_key.label() != markup {
                p.cpu_key.set_markup(&markup);
            }
        }

        // One click down: cores and each app, memory, audio, fans. Only
        // refresh a fold's body while it is expanded.
        p.cores_fold.set(
            &if s.cpu_apps.is_empty() {
                String::new()
            } else {
                cpu_line_text(&s.cpu_apps)
            },
            &format!("{threads} threads"),
        );
        if p.cores_fold.is_open() {
            p.cores.area.set_visible(!m.cpu.cores.is_empty());
            p.cores.set(&m.cpu.cores);
            p.cpu_apps.set(cpu_rows(&s.cpu_apps, m.cpu.threads));
        }

        p.mem_fold.root.set_visible(!s.apps.is_empty());
        p.mem_fold.set(
            &s.apps
                .first()
                .map(|a| format!("{} {}", a.name, human(a.mem)))
                .unwrap_or_default(),
            &format!("{} apps", s.apps.len()),
        );
        if p.mem_fold.is_open() {
            let total = mem.total.max(1) as f64;
            let rows: Vec<RowData> = s
                .apps
                .iter()
                .take(6)
                .map(|a| {
                    let (right, meter, class) = match a.cap {
                        Some(cap) => {
                            let pct = a.mem as f32 / cap.max(1) as f32 * 100.0;
                            (
                                format!("{} / {}", human(a.mem), human(cap)),
                                a.mem as f64 / cap.max(1) as f64,
                                level_class(pct, 75.0, 90.0),
                            )
                        }
                        None => (human(a.mem), a.mem as f64 / total, ""),
                    };
                    RowData {
                        name: a.name.clone(),
                        detail: a.detail.clone(),
                        right,
                        meter: Some(meter),
                        meter_class: if a.cap.is_some() && class.is_empty() {
                            "go"
                        } else {
                            class
                        },
                        ..Default::default()
                    }
                })
                .collect();
            p.apps.set(rows);
        }

        let has_audio =
            s.audio.graph.is_some() || !s.audio.streams.is_empty() || !s.audio.midi.is_empty();
        p.audio_fold.root.set_visible(has_audio);
        let what = s
            .audio
            .streams
            .first()
            .map(|st| {
                format!(
                    "{} · {}",
                    st.card,
                    if st.capture { "recording" } else { "playing" }
                )
            })
            .or_else(|| {
                s.audio
                    .graph
                    .as_ref()
                    .map(|g| format!("PipeWire · {}", khz(g.rate)))
            })
            .unwrap_or_default();
        let aside = match &s.audio.graph {
            Some(g) if g.xruns_minute > 0 => format!("{} dropouts/min", g.xruns_minute),
            Some(g) => format!("{:.1} ms", g.latency_ms()),
            None => String::new(),
        };
        p.audio_fold.set(&what, &aside);
        if p.audio_fold.is_open() {
            p.audio.set(audio_rows(&s.audio));
        }

        let mut fan_summary = Vec::with_capacity(m.fans.len() + m.gpus.len());
        fan_summary.extend(m.fans.iter().map(|f| format!("{} {} RPM", f.name, f.rpm)));
        fan_summary.extend(
            m.gpus
                .iter()
                .filter_map(|g| g.fan.map(|f| format!("{} {f:.0}%", g.name))),
        );
        p.fans_fold.root.set_visible(!fan_summary.is_empty());
        p.fans_fold.set(&fan_summary.join(" · "), "");
        if p.fans_fold.is_open() {
            let mut fans: Vec<RowData> = m
                .fans
                .iter()
                .map(|f| RowData {
                    name: f.name.clone(),
                    right: format!("{} RPM", f.rpm),
                    ..Default::default()
                })
                .collect();
            fans.extend(m.gpus.iter().filter_map(|g| {
                g.fan.map(|f| RowData {
                    name: g.name.clone(),
                    right: format!("{f:.0}%"),
                    meter: Some(f as f64 / 100.0),
                    ..Default::default()
                })
            }));
            p.fans.set(fans);
        }

        let hurt = m.health.oomd.len() + m.health.crashes.len();
        p.damage_fold.root.set_visible(hurt > 0);
        if hurt > 0 {
            let kills = m.health.oomd.iter().map(|k| k.unit.as_str());
            let names: Vec<&str> = kills
                .chain(m.health.crashes.iter().map(|c| c.name()))
                .collect();
            p.damage_fold.set(&names.join(" · "), &hurt.to_string());
            if p.damage_fold.is_open() {
                p.damage.set(damage_rows(s));
            }
        }

        p.boot_fold.root.set_visible(s.boot_timeline.is_some());
        if let Some(bt) = &s.boot_timeline {
            let warns = bt.spans.iter().filter(|x| x.status == "warn").count();
            let fails = bt.spans.iter().filter(|x| x.status == "fail").count();
            let summary = format!("{} · {} · {} ms", bt.profile, bt.compositor, bt.total_ms);
            let tone = if fails > 0 {
                "stop"
            } else if warns > 0 {
                "caution"
            } else {
                ""
            };
            p.boot_fold.set(&summary, tone);
            if p.boot_fold.is_open() {
                let mut spans = bt.spans.clone();
                spans.sort_by(|a, b| {
                    let rank = |st: &str| match st {
                        "fail" => 0,
                        "warn" => 1,
                        _ => 2,
                    };
                    rank(&a.status)
                        .cmp(&rank(&b.status))
                        .then_with(|| b.duration_ms.cmp(&a.duration_ms))
                });
                let max_ms = spans
                    .iter()
                    .map(|x| x.duration_ms)
                    .max()
                    .unwrap_or(1)
                    .max(1);
                let rows: Vec<RowData> = spans
                    .into_iter()
                    .take(8)
                    .map(|sp| RowData {
                        name: format!("S{} {}", sp.stage, sp.name),
                        detail: sp.detail.unwrap_or_default(),
                        right: format!("{} ms", sp.duration_ms),
                        right_class: match sp.status.as_str() {
                            "fail" => "stop",
                            "warn" => "caution",
                            _ => "",
                        },
                        meter: Some(sp.duration_ms as f64 / max_ms as f64),
                        meter_class: match sp.status.as_str() {
                            "fail" => "stop",
                            "warn" => "caution",
                            _ => "",
                        },
                        ..Default::default()
                    })
                    .collect();
                p.boot_rows.set(rows);
            }
        }
    }

    fn render_chart(&self, s: &Snapshot, cfg: &Config, lamp: &rh_core::config::LampConfig) {
        let p = &self.machine;
        let m = &s.machine;
        let v = &p.vitals;
        let gpu = m.gpus.first();
        let mem = &m.memory;
        let n = &m.network;
        let units = &cfg.network.units;
        let cpu_limit = lamp.cpu_temp(m.cpu.temp_limit);
        let cpu_floor = |lo: Option<(f32, f32)>| 30f32.min(lo.map_or(30.0, |r| r.0 - 5.0));

        // The chart: whichever reading was clicked, on the scale its gauge uses.
        let mut metric = p.metric.get();
        let shown = |m: Metric| match m {
            Metric::CpuTemp => v.cpu_temp.root.is_visible(),
            Metric::Gpu => v.gpu.root.is_visible(),
            Metric::Waiting => v.wait.root.is_visible(),
            _ => true,
        };
        if !shown(metric) {
            metric = Metric::Cpu;
        }
        for (mm, vv) in v.each() {
            set_css_class(&vv.root, "picked", mm == metric);
        }
        let span = p.span.get();
        let title = format!("{} · {}", metric.title(), span.words());
        if p.chart_title.label() != title {
            p.chart_title.set_label(&title);
        }
        if span != Span::Minute {
            self.want_trend(span);
        }
        let trend_guard = p.trend.borrow();
        let trend_entry = trend_guard.as_ref().filter(|(ts, _, _)| *ts == span);
        if let Some((_, at, _)) = trend_entry {
            if span != Span::Minute {
                let (w_bits, a_bits) = match metric {
                    Metric::CpuTemp => (cpu_limit.warn.to_bits(), cpu_limit.act.to_bits()),
                    Metric::Waiting => (lamp.mem_pressure_warn.to_bits(), 0),
                    _ => (0, 0),
                };
                let key = (metric, span, *at, units.clone(), w_bits, a_bits);
                if p.chart_cache_key.borrow().as_ref() == Some(&key) {
                    return;
                }
                *p.chart_cache_key.borrow_mut() = Some(key);
            } else {
                *p.chart_cache_key.borrow_mut() = None;
            }
        } else {
            *p.chart_cache_key.borrow_mut() = None;
        }
        let trend = trend_entry.map(|(_, _, t)| t);
        type Band = Vec<(f64, f32, f32)>;
        let source = |name: &str, values: &[f32]| -> (Vec<(f64, f32)>, Band) {
            if span == Span::Minute {
                return (crate::widgets::place(values, &m.times), vec![]);
            }
            let Some(series) = trend.and_then(|t| t.get(name).map(|s| (t, s))) else {
                return (vec![], vec![]);
            };
            let (t, s) = series;
            let at = |q: &rh_core::model::TrendPoint| 1.0 - (t.end - (q.t + t.step / 2.0)) / t.span;
            (
                s.points.iter().map(|q| (at(q), q.mean)).collect(),
                s.points.iter().map(|q| (at(q), q.lo, q.hi)).collect(),
            )
        };
        let extent = |pts: &[(f64, f32)], band: &Band| -> Option<(f32, f32)> {
            let mut lo = f32::INFINITY;
            let mut hi = f32::NEG_INFINITY;
            let mut any = false;
            if band.is_empty() {
                for &(at, v) in pts {
                    if at >= 0.0 {
                        lo = lo.min(v);
                        hi = hi.max(v);
                        any = true;
                    }
                }
            } else {
                for &(_, l, h) in band {
                    lo = lo.min(l);
                    hi = hi.max(h);
                    any = true;
                }
            }
            any.then_some((lo, hi))
        };
        let empty = if span == Span::Minute {
            "Collecting the last minute"
        } else if p.fetching.get() && trend.is_none() {
            "Asking the daemon"
        } else {
            "No history yet: the daemon keeps a day"
        };
        let percent = |name: &str, values: &[f32]| {
            let (points, band) = source(name, values);
            ChartSpec {
                points,
                band,
                min: 0.0,
                max: 100.0,
                warn: None,
                fmt: ChartFmt::Percent,
                axis: span.axis(),
                empty,
            }
        };
        let spec = match metric {
            Metric::Cpu => percent("cpu", &m.cpu.history),
            Metric::Gpu => percent("gpu", gpu.map(|g| g.history.as_slice()).unwrap_or(&[])),
            Metric::Memory => percent("memory", &mem.history),
            Metric::CpuTemp => {
                let (points, band) = source("cpu.temp", &m.cpu.temp_history);
                let ext = extent(&points, &band);
                ChartSpec {
                    min: cpu_floor(ext),
                    max: cpu_limit.act.max(ext.map_or(0.0, |e| e.1)),
                    points,
                    band,
                    warn: Some((cpu_limit.warn, format!("heads-up {:.0}°C", cpu_limit.warn))),
                    fmt: ChartFmt::Celsius,
                    axis: span.axis(),
                    empty,
                }
            }
            Metric::Waiting => {
                let (points, band) = source("waiting", &m.pressure.history);
                let ext = extent(&points, &band);
                ChartSpec {
                    max: 25f32.max(ext.map_or(0.0, |e| e.1)),
                    min: 0.0,
                    points,
                    band,
                    warn: Some((
                        lamp.mem_pressure_warn,
                        format!("memory heads-up {:.0}%", lamp.mem_pressure_warn),
                    )),
                    fmt: ChartFmt::Percent1,
                    axis: span.axis(),
                    empty,
                }
            }
            Metric::Network => {
                let (points, band) = if span == Span::Minute {
                    let net_hist = busier(&n.down_history, &n.up_history);
                    (crate::widgets::place(&net_hist, &m.times), vec![])
                } else {
                    source("network", &[])
                };
                let ext = extent(&points, &band);
                ChartSpec {
                    min: 0.0,
                    max: ext.map_or(0.0, |e| e.1).max(100_000.0) * 1.15,
                    points,
                    band,
                    warn: None,
                    fmt: if units == "bits" {
                        ChartFmt::BitsRate
                    } else {
                        ChartFmt::BytesRate
                    },
                    axis: span.axis(),
                    empty,
                }
            }
        };
        p.chart.set(spec);
    }

    fn render_network(&self, s: &Snapshot, cfg: &Config) {
        let units = &cfg.network.units;
        let rate = |b: f64| rh_core::collect::net::rate_in(b, units);
        let rows: Vec<RowData> = s
            .machine
            .network
            .links
            .iter()
            .map(|l| {
                let mut detail = vec![];
                if l.wireless {
                    detail.push("Wi-Fi".to_string());
                }
                if let Some(sp) = l.speed {
                    detail.push(rh_core::collect::net::speed(sp));
                }
                if let Some(dbm) = l.signal_dbm {
                    detail.push(format!("{dbm:.0} dBm"));
                }
                if !l.up {
                    detail.push("down".into());
                }
                let slow = matches!((l.speed, l.best_speed), (Some(a), Some(b)) if a < b);
                // How full the link is, the busier direction against its speed.
                let full = l
                    .speed
                    .filter(|_| l.up)
                    .map(|sp| (l.down.max(l.up_rate) * 8.0) / (sp as f64 * 1_000_000.0));
                let mut right = if l.up {
                    format!("\u{2193} {} \u{2191} {}", rate(l.down), rate(l.up_rate))
                } else {
                    String::new()
                };
                if let Some(f) = full {
                    right.push_str(&format!(" · {:.0}%", f * 100.0));
                }
                if l.errors_minute > 0 {
                    right = format!("{} errors/min · {right}", l.errors_minute);
                }
                if l.flaps_minute > 0 {
                    right = format!("{} drops/min · {right}", l.flaps_minute);
                }
                let trouble = slow || l.errors_minute >= 10 || l.flaps_minute >= 2;
                RowData {
                    name: l.name.clone(),
                    detail: detail.join(" · "),
                    right,
                    right_class: if trouble { "caution" } else { "" },
                    meter: full,
                    meter_class: if trouble { "caution" } else { "go" },
                    tip: if slow {
                        "Running below the best speed it negotiated since it was plugged in: often a bad cable".into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                }
            })
            .collect();
        self.network.links.set(rows);

        let n = &s.machine.network;
        self.network.hops.set(hop_states(n));
        let line = route_text(n);
        if self.network.route_line.label() != line {
            self.network.route_line.set_label(&line);
        }

        self.network.traffic.set(flows(s, units));
        let idle = idle_text(s);
        self.network.idle.set_visible(!idle.is_empty());
        if self.network.idle.label() != idle {
            self.network.idle.set_label(&idle);
        }
        let uncounted = uncounted_text(s, units);
        self.network.uncounted.set_visible(uncounted.is_some());
        if let Some(u) = uncounted {
            if self.network.uncounted.label() != u {
                self.network.uncounted.set_label(&u);
            }
        }
        let n_apps = s.net_apps.len();
        let peers: usize = s
            .net_apps
            .iter()
            .map(|a| a.peer_count.max(a.peers.len()))
            .sum();
        self.network.conns_fold.set(
            "every app's peers, by address",
            &format!("{n_apps} apps · {peers} peers"),
        );
        if self.network.conns_fold.is_open() {
            let all = self.apps_all.get();
            let limit = if all { usize::MAX } else { APPS_SHOWN };
            self.network.apps.set(app_rows(s, units, limit));
            self.network.apps_more.set_visible(n_apps > APPS_SHOWN);
            let more = if all {
                "Show fewer".to_string()
            } else {
                format!("Show all {n_apps}")
            };
            if self.network.apps_more.label().as_deref() != Some(more.as_str()) {
                self.network.apps_more.set_label(&more);
            }
        }
        let has_ip = n.public_ip.is_some() || n.public_ipv6.is_some();
        let shown = self.ip_shown.get();
        let rows = path_rows(n, shown, units);
        self.network.path.root.set_visible(!rows.is_empty());
        self.network.path.set(rows);
        self.network.ip_button.set_visible(has_ip);
        let ip_label = if shown {
            "Hide public IP"
        } else {
            "Show public IP"
        };
        if self.network.ip_button.label().as_deref() != Some(ip_label) {
            self.network.ip_button.set_label(ip_label);
        }
        let hosts: Vec<RowData> = s
            .remotes
            .iter()
            .map(|h| {
                let (right, class) = if h.auth_failed {
                    ("bad token".to_string(), "stop")
                } else if h.unseen {
                    ("not seen: Switchyard is not answering".to_string(), "")
                } else if h.blind {
                    ("blind".to_string(), "caution")
                } else if h.stale {
                    ("stale".to_string(), "caution")
                } else if h.online {
                    let words = h
                        .reasons
                        .first()
                        .map(|r| r.text.clone())
                        .unwrap_or_else(|| "calm".into());
                    (words, status(h.level).class())
                } else if h.ever && h.sleeps {
                    ("asleep or off".to_string(), "")
                } else if h.ever || h.overdue {
                    ("not answering".to_string(), "caution")
                } else {
                    ("never answered".to_string(), "")
                };
                let mut detail = if h.hostname.is_empty() {
                    h.addr.clone()
                } else {
                    format!("{} · {}", h.hostname, h.addr)
                };
                if h.session {
                    detail.push_str(" · recording");
                }
                RowData {
                    name: h.name.clone(),
                    detail,
                    right,
                    right_class: class,
                    ..Default::default()
                }
            })
            .collect();
        self.network.hosts_card.set_visible(!hosts.is_empty());
        self.network.hosts.set(hosts);
    }

    fn render_storage(&self, s: &Snapshot, t: &rh_core::config::LampConfig, local_view: bool) {
        // All local space as one bar, split by disk.
        let local: Vec<&rh_core::model::Disk> = s
            .disks
            .iter()
            .filter(|d| d.kind == DiskKind::Local && !d.filesystems.is_empty())
            .collect();
        let size = |d: &rh_core::model::Disk| {
            d.filesystems
                .iter()
                .fold((0u64, 0u64), |(u, t), f| (u + f.used, t + f.total))
        };
        let (used, total) = local.iter().fold((0u64, 0u64), |(u, t), d| {
            let (du, dt) = size(d);
            (u + du, t + dt)
        });
        self.storage.space_card.set_visible(total > 0);
        if total > 0 {
            let space_aside = format!(
                "{} FREE OF {}",
                human(total.saturating_sub(used)),
                human(total)
            );
            if self.storage.space_aside.label() != space_aside {
                self.storage.space_aside.set_label(&space_aside);
            }
            let named = 4;
            let parts: Vec<Part> = local
                .iter()
                .enumerate()
                .map(|(i, d)| Part {
                    share: size(d).0 as f64 / total as f64,
                    color: i.min(named),
                    hatched: false,
                })
                .collect();
            self.storage.space.set(parts);
            let mut names: Vec<(String, Option<usize>)> = local
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let name = d.model.clone().unwrap_or_else(|| d.name.clone());
                    (format!("{name} {}", human(size(d).0)), Some(i.min(named)))
                })
                .collect();
            names.push(("free".into(), None));
            let ink = self
                .ink
                .get()
                .unwrap_or_else(|| Ink::of(&self.storage.space_key));
            let markup = key_markup(&ink, &names);
            if self.storage.space_key.label() != markup {
                self.storage.space_key.set_markup(&markup);
            }
        }

        let mut rows = vec![];
        for d in &s.disks {
            let name = match (d.kind, &d.model) {
                (DiskKind::Network, _) => {
                    let src = d.name.trim_start_matches("//");
                    match src.split_once('/') {
                        Some((host, share)) => format!("{host} · {share}"),
                        None => src.to_string(),
                    }
                }
                (DiskKind::OnDemand, _) => d.name.clone(),
                (_, Some(m)) => m.clone(),
                (_, None) => d.name.clone(),
            };
            let detail = match d.kind {
                DiskKind::Local => d.name.clone(),
                DiskKind::Network => "network share".into(),
                DiskKind::OnDemand => "automount".into(),
            };
            let (right, right_class, gauge) = match (d.kind, d.temp) {
                (DiskKind::OnDemand, _) => ("not mounted, not woken".to_string(), "", None),
                (_, Some(temp)) => {
                    let limit = t.drive_temp(d.temp_limit);
                    let level = s.lamp.level_of(&format!("drive:{}", d.name));
                    let class = if level == Level::Calm {
                        ""
                    } else {
                        status(level).class()
                    };
                    (
                        format!("{temp:.0}°C · limit {:.0}", limit.act),
                        status(level).class(),
                        Some(GaugeSpec {
                            min: 20f32.min(temp),
                            max: limit.act.max(temp),
                            now: temp,
                            warn: Some(limit.warn),
                            tone: class,
                            ..Default::default()
                        }),
                    )
                }
                _ => (String::new(), "", None),
            };
            rows.push(RowData {
                name,
                detail,
                right,
                right_class,
                head: true,
                gauge,
                tip: if d.temp.is_some() {
                    "The drive's temperature: yellow where the lamp gives a heads-up, up to where the drive slows itself".into()
                } else {
                    String::new()
                },
                ..Default::default()
            });
            if d.kind == DiskKind::OnDemand {
                continue;
            }
            for f in &d.filesystems {
                let more = if f.mounts.len() > 1 {
                    format!(" +{}", f.mounts.len() - 1)
                } else {
                    String::new()
                };
                let pct = f.used_pct();
                let (right, right_class) = if f.turned_readonly {
                    ("turned read-only".to_string(), "stop")
                } else if f.stale {
                    (f.stale_text(), "caution")
                } else if f.slow() {
                    (
                        format!("slow · {} of {} · {pct:.0}%", human(f.used), human(f.total)),
                        "caution",
                    )
                } else {
                    (
                        format!("{} of {} · {pct:.0}%", human(f.used), human(f.total)),
                        "",
                    )
                };
                let detail = match f.probe_ms {
                    Some(ms) => format!("{} · {ms:.0} ms", f.fstype),
                    None => f.fstype.clone(),
                };
                let level = s.lamp.level_of(&format!("fs:{}", f.mounts[0]));
                rows.push(RowData {
                    name: format!("{}{more}", tilde(&f.mounts[0])),
                    detail,
                    right,
                    right_class,
                    gauge: Some(GaugeSpec {
                        min: 0.0,
                        max: 100.0,
                        now: pct,
                        warn: Some(t.disk_warn),
                        act: Some(t.disk_act),
                        fill: true,
                        tone: if level == Level::Calm { "" } else { status(level).class() },
                        ..Default::default()
                    }),
                    tip: format!(
                        "{} free. Yellow from {:.0}% full (unless over {} GiB stay free), red from {:.0}%.",
                        human(f.avail),
                        t.disk_warn,
                        t.disk_ample_gb,
                        t.disk_act
                    ),
                    ..Default::default()
                });
            }
        }
        self.storage.rows.set(rows);

        let p = &self.storage;
        for (card, rows, list) in [
            (&p.health_card, &p.health, drive_health_rows(s)),
            (&p.snapshots_card, &p.snapshots, snapshot_rows(s)),
        ] {
            card.set_visible(!list.is_empty());
            rows.set(list);
        }
        self.render_reclaim(&s.reclaim, local_view);
    }

    /// The trash and the caches. Only this machine's can be opened or
    /// emptied from here.
    fn render_reclaim(&self, list: &[Reclaim], local: bool) {
        let p = &self.storage;
        p.reclaim_card.set_visible(!list.is_empty());
        {
            let shown = p.reclaim_shown.borrow();
            if shown.0 == list && shown.1 == local {
                return;
            }
        }
        *p.reclaim_shown.borrow_mut() = (list.to_vec(), local);
        if let Some(a) = &p.reclaim_aside {
            a.set_label(&human(list.iter().map(|r| r.bytes).sum()));
        }
        while let Some(c) = p.reclaim.first_child() {
            p.reclaim.remove(&c);
        }
        for r in list {
            let name = match r.kind.as_str() {
                "trash" => "Trash",
                "packages" => "Package cache",
                "agent-storage" => "Agent storage",
                _ => r
                    .path
                    .rsplit('/')
                    .find(|s| !s.is_empty())
                    .unwrap_or(&r.path),
            };
            let least = if r.partial { "+" } else { "" };
            let about = format!("{}{least} · {}", human(r.bytes), tilde(&r.path));
            let (name, path) = (label(name, &[]), label(&about, &["detail", "num"]));
            path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            for l in [&name, &path] {
                l.set_xalign(0.0);
            }
            let what = gtk::Box::new(gtk::Orientation::Vertical, 0);
            what.set_hexpand(true);
            what.append(&name);
            what.append(&path);
            if r.partial {
                path.set_tooltip_text(Some("At least this much: part of it is not yours to read"));
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.add_css_class("row");
            row.append(&what);
            if local {
                let dir = match r.kind.as_str() {
                    "trash" => format!("{}/files", r.path),
                    _ => r.path.clone(),
                };
                let open = self.closing_button("Open", move || open_directory(&dir));
                open.set_tooltip_text(Some("Look inside"));
                row.append(&open);
                let tip = match r.kind.as_str() {
                    "trash" => "Opens a terminal that shows what is in it and asks before it deletes",
                    "packages" => "Opens a terminal that shows which old versions would go and asks before it deletes",
                    "agent-storage" => "Opens a terminal that previews safe T3 worktree and cold transcript cleanup and asks before applying",
                    _ => "",
                };
                if !tip.is_empty() {
                    let kind = r.kind.clone();
                    let clean = self.closing_button("Clean", move || {
                        let mut c = std::process::Command::new(rh_core::paths::rh());
                        launch(c.args(["clean", &kind, "--window"]));
                    });
                    clean.set_tooltip_text(Some(tip));
                    row.append(&clean);
                }
            }
            p.reclaim.append(&row);
        }
    }

    /// A small button that does something outside the drawer, so the drawer
    /// closes.
    fn closing_button(&self, text: &str, act: impl Fn() + 'static) -> gtk::Button {
        let b = gtk::Button::with_label(text);
        b.add_css_class("line-button");
        b.add_css_class("small");
        b.set_valign(gtk::Align::Center);
        let me = self.me.borrow().clone();
        b.connect_clicked(move |_| {
            act();
            if let Some(d) = me.upgrade() {
                d.shell.close(Close::Asked);
            }
        });
        b
    }

    fn render_ports(&self, s: &Snapshot) {
        let p = &self.ports;
        if p.last_ports.borrow().as_deref() == Some(s.ports.as_slice()) {
            return;
        }
        let text = ports_summary(&s.ports);
        if p.summary.label() != text {
            p.summary.set_label(&text);
        }
        let [open, address, local] = port_groups(&s.ports);
        for (card, rows, list) in [
            (&p.open_card, &p.open, open),
            (&p.address_card, &p.address, address),
            (&p.local_card, &p.local, local),
        ] {
            card.set_visible(!list.is_empty());
            rows.set(list);
        }
        *p.last_ports.borrow_mut() = Some(s.ports.clone());
    }
}

impl Board {
    fn render_updates(&self, s: &Snapshot, local: bool) {
        let (p, u) = (&self.updates, &s.updates);
        self.render_run(s, local);
        let text = u.sentence(s.job(), s.now);
        if p.summary.label() != text {
            p.summary.set_label(&text);
        }
        let old = s.now - u.checked > rh_core::updates::OLD_AFTER;
        for (class, on) in [
            ("caution", u.reboot.is_some()),
            ("plain", u.reboot.is_none() && old),
        ] {
            set_css_class(&p.summary, class, on);
        }

        let pending_changed = p.last_pending.borrow().as_deref() != Some(u.pending.as_slice());
        if pending_changed {
            *p.last_pending.borrow_mut() = Some(u.pending.clone());
            p.boot_dirty.set(true);
            p.changed_dirty.set(true);
            p.rebuilt_dirty.set(true);
        }
        if p.boot_dirty.get() {
            let boot = update_rows(u, UpdateGroup::Boot);
            p.boot_card.set_visible(!boot.is_empty());
            if let Some(l) = &p.boot_aside {
                let aside = if u.pending.iter().any(|x| x.reboot) {
                    "ENDS IN A REBOOT"
                } else {
                    ""
                };
                if l.label() != aside {
                    l.set_label(aside);
                }
            }
            p.boot.set(boot);
            p.boot_dirty.set(false);
        }
        for (fold, rows, group, what, dirty) in [
            (
                &p.changed_fold,
                &p.changed,
                UpdateGroup::Changed,
                "new versions",
                &p.changed_dirty,
            ),
            (
                &p.rebuilt_fold,
                &p.rebuilt,
                UpdateGroup::Rebuild,
                "same version, packaged again",
                &p.rebuilt_dirty,
            ),
        ] {
            if pending_changed {
                let n = u.count(group);
                fold.root.set_visible(n > 0);
                fold.set(what, &n.to_string());
            }
            if fold.is_open() && dirty.get() {
                rows.set(update_rows(u, group));
                dirty.set(false);
            }
        }

        p.firmware_card.set_visible(!u.firmware.is_empty());
        p.firmware.set(firmware_rows(u));

        p.news_card.set_visible(!u.news.is_empty());
        if *p.news_shown.borrow() != u.news {
            *p.news_shown.borrow_mut() = u.news.clone();
            while let Some(c) = p.news.first_child() {
                p.news.remove(&c);
            }
            for n in &u.news {
                let l = label(&n.title, &[]);
                l.set_wrap(true);
                l.set_xalign(0.0);
                let b = gtk::Button::new();
                b.set_child(Some(&l));
                b.add_css_class("line-button");
                b.set_tooltip_text(Some(&format!("Open {}", n.link)));
                let (link, me) = (n.link.clone(), self.me.borrow().clone());
                b.connect_clicked(move |_| {
                    let _ = gtk::gio::AppInfo::launch_default_for_uri(
                        &link,
                        None::<&gtk::gio::AppLaunchContext>,
                    );
                    if let Some(d) = me.upgrade() {
                        d.shell.close(Close::Asked);
                    }
                });
                p.news.append(&b);
            }
        }
        p.facts.set(update_facts(u, s.now));
    }
}

impl Board {
    /// The update run's card and the buttons that start one. Only this
    /// machine's updates can be started from here.
    fn render_run(&self, s: &Snapshot, local: bool) {
        use rh_core::model::RunState;
        let p = &self.updates;
        let run = s.updates.run.as_ref();
        p.run_card.set_visible(run.is_some());
        if let Some(r) = run {
            let text = r.text(s.now);
            if p.run_text.label() != text {
                p.run_text.set_label(&text);
            }
            if let Some(a) = &p.run_aside {
                let aside = r.brief(s.now).to_uppercase();
                if a.label() != aside {
                    a.set_label(&aside);
                }
            }
            set_css_class(
                &p.run_card,
                "run-caution",
                matches!(
                    r.state,
                    RunState::Waiting | RunState::Failed | RunState::Stopped
                ),
            );
        }
        let live = run.is_some_and(|r| r.state.live());
        p.actions.set_visible(local && s.updates.supported);
        p.go_term.set_visible(live);
        p.go_now.set_visible(!live);
        p.go_at.set_visible(!live);
        let job = s.job().filter(|_| !live);
        p.go_after.set_visible(job.is_some());
        if let Some(j) = job {
            let text = format!("After {}", rh_core::truncate_chars(j, 24));
            if p.go_after.label().is_none_or(|l| l.as_str() != text) {
                p.go_after.set_label(&text);
            }
        }
        // The pick goes first: after the job when one runs.
        set_css_class(&p.go_now, "primary", job.is_none());
    }
}

/// Computes the display order of verdict reason keys while keeping existing rows
/// anchored in place across 1 Hz updates until the drawer hides or a condition clears.
fn stable_reason_order(prev: &[String], lit: &[&str], acked: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lit.len() + acked.len());
    for k in prev {
        if (lit.contains(&k.as_str()) || acked.contains(&k.as_str())) && !out.contains(k) {
            out.push(k.clone());
        }
    }
    for k in lit.iter().chain(acked.iter()) {
        if !out.iter().any(|x| x == k) {
            out.push((*k).to_string());
        }
    }
    out
}

fn apply_ack_style(row: &gtk::Box, btn: &gtk::Button, acked: bool) {
    set_css_class(row, "acked", acked);
    if acked {
        if btn.label().as_deref() != Some("Undo") {
            btn.set_label("Undo");
        }
        btn.set_tooltip_text(Some("Light the lamp for this again"));
    } else {
        if btn.label().as_deref() != Some("Ack") {
            btn.set_label("Ack");
        }
        btn.set_tooltip_text(Some(
            "Stop lighting the lamp for this until it clears or gets worse",
        ));
    }
}

fn remote_reason_target(key: &str, remotes: &[RemoteHost]) -> Option<(String, String)> {
    let rest = key.strip_prefix(rh_core::lamp::REMOTE_KEY)?;
    let (host, subkey) = rest.split_once(':')?;
    let r = remotes.iter().find(|h| h.name == host && h.inspectable)?;
    let tab = r
        .reasons
        .iter()
        .find(|x| x.key == subkey)
        .and_then(|x| tab_id(&x.tab))
        .unwrap_or("machine");
    Some((host.to_string(), tab.to_string()))
}

fn build_reason_row(
    me: std::rc::Weak<Board>,
    r: &rh_core::model::Reason,
    acked: bool,
) -> ReasonRow {
    let b = gtk::Button::with_label(&r.text);
    b.set_hexpand(true);
    let body_label = b.child().and_downcast::<gtk::Label>();
    if let Some(l) = &body_label {
        l.set_xalign(0.0);
        l.set_wrap(true);
    }
    let key_cell = Rc::new(RefCell::new(r.key.clone()));
    let tab_cell = Rc::new(RefCell::new(r.tab.clone()));
    {
        let key_ref = key_cell.clone();
        let tab_ref = tab_cell.clone();
        let w = me.clone();
        b.connect_clicked(move |_| {
            if let Some(d) = w.upgrade() {
                if d.focus.borrow().is_none() {
                    let target = d
                        .snap
                        .borrow()
                        .as_ref()
                        .and_then(|s| remote_reason_target(&key_ref.borrow(), &s.remotes));
                    if let Some((host, tab)) = target {
                        d.set_focus(Some(host));
                        d.select(&tab);
                        return;
                    }
                }
                d.select(&tab_ref.borrow());
            }
        });
    }
    let a = gtk::Button::with_label(if acked { "Undo" } else { "Ack" });
    a.add_css_class("ack");
    a.set_valign(gtk::Align::Center);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    apply_ack_style(&row, &a, acked);
    let acked_cell = Rc::new(Cell::new(acked));
    let pending_until = Rc::new(Cell::new(None));
    {
        let acked_ref = acked_cell.clone();
        let pending_ref = pending_until.clone();
        let row_ref = row.clone();
        let key = r.key.clone();
        let drawer_weak = me;
        a.connect_clicked(move |btn| {
            let was_acked = acked_ref.get();
            let next_acked = !was_acked;
            acked_ref.set(next_acked);
            pending_ref.set(Some(Instant::now() + Duration::from_millis(500)));
            btn.set_sensitive(false);
            apply_ack_style(&row_ref, btn, next_acked);
            send_quiet(if was_acked {
                Request::Unack { key: key.clone() }
            } else {
                Request::Ack {
                    key: key.clone(),
                    secs: None,
                }
            });
            let btn_weak = btn.downgrade();
            let pending_done = pending_ref.clone();
            let drawer_done = drawer_weak.clone();
            glib::timeout_add_local_once(Duration::from_millis(500), move || {
                pending_done.set(None);
                if let Some(b) = btn_weak.upgrade() {
                    b.set_sensitive(true);
                }
                if let Some(d) = drawer_done.upgrade() {
                    if d.shell.is_open() {
                        d.render();
                    }
                }
            });
        });
    }
    row.append(&b);
    row.append(&a);
    ReasonRow {
        row,
        body: b,
        body_label,
        ack_btn: a,
        acked: acked_cell,
        key: key_cell,
        tab: tab_cell,
        pending_until,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(
        port: u16,
        proto: &str,
        exposure: &str,
        process: &str,
        cwd: Option<&str>,
    ) -> rh_core::model::Port {
        rh_core::model::Port {
            proto: proto.into(),
            port,
            addr: if exposure == "address" {
                "224.0.0.251".into()
            } else {
                String::new()
            },
            exposure: exposure.into(),
            uid: 1000,
            process: Some(process.into()),
            cwd: cwd.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn ports_group_by_who_can_reach_them_and_fold_by_app() {
        let ports = vec![
            port(8446, "tcp", "all", "waybill", None),
            port(5353, "udp", "address", "chrome", None),
            port(53, "tcp", "local", "resolved", None),
            port(53, "udp", "local", "resolved", None),
            port(37487, "tcp", "local", "antigravity", Some("/x/a")),
            port(38285, "tcp", "local", "antigravity", Some("/x/b")),
            port(38709, "tcp", "local", "antigravity", Some("/x/a")),
            port(3773, "tcp", "local", "t3", Some("/x/a")),
        ];
        let [open, address, local] = port_groups(&ports);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].name, ":8446");
        assert_eq!(open[0].right, "");
        assert_eq!(address[0].right, "224.0.0.251");
        let names: Vec<&str> = local.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, [":53 tcp+udp", "3 ports", ":3773"]);
        assert_eq!(local[1].detail, "antigravity · 2 directories");
        assert_eq!(local[1].tip, ":37487, :38285, :38709");
        assert_eq!(
            ports_summary(&ports),
            "1 open to the network · 1 on one address · 6 on this machine only"
        );
    }

    #[test]
    fn the_sentence_says_what_waits_and_who_is_busy() {
        let mut s = Snapshot::default();
        s.machine.cpu.threads = 16;
        let psi = |v: f32| {
            Some(rh_core::model::Psi {
                some10: v,
                ..Default::default()
            })
        };
        s.machine.pressure.cpu = psi(0.4);
        s.machine.pressure.io = psi(0.2);
        s.cpu_apps = vec![rh_core::model::CpuApp {
            name: "Godot".into(),
            recent: 2.4,
            yields: true,
            ..Default::default()
        }];
        assert_eq!(
            summary_text(&s),
            "Calm. Nothing is waiting on CPU, memory or disk. Busiest is Godot, 2.4 of 16 cores, and it yields to you."
        );
        s.machine.pressure.io = psi(12.0);
        s.cpu_apps[0].recent = 0.1;
        assert_eq!(
            summary_text(&s),
            "Calm. Work waits on disk 12% of the time. Nothing is busy."
        );
    }

    #[test]
    fn the_way_out_says_which_hop_failed() {
        let reach = |ok: bool, ever: bool| {
            Some(rh_core::model::Reach {
                target: "192.168.1.1".into(),
                ok,
                ms: ok.then_some(0.2),
                ever,
                ..Default::default()
            })
        };
        let mut n = rh_core::model::Network {
            probed: true,
            route: Some(Default::default()),
            gateway: reach(true, true),
            ..Default::default()
        };
        let hops = hop_states(&n);
        assert_eq!(hops[1].0, HopState::Up(Some(0.2)));
        assert_eq!(hops[1].0.class(), "go");
        // The internet check is off: untested, not failed.
        assert_eq!(hops[2].0, HopState::Unchecked);
        // A router that has never answered ping says nothing by its silence.
        n.gateway = reach(false, false);
        assert_eq!(hop_states(&n)[1].0, HopState::Quiet);
        // One that answered and stopped is where it breaks.
        n.gateway = reach(false, true);
        assert_eq!(hop_states(&n)[1].0, HopState::Down);
        // No default route at all.
        n.route = None;
        assert_eq!(hop_states(&n)[1].0, HopState::Down);
    }

    #[test]
    fn updates_put_what_matters_first() {
        use rh_core::model::{Update, Updates, Upgrade};
        let mut u = Updates {
            supported: true,
            checked: 1_000_000.0,
            last: Some(Upgrade {
                at: 1_000_000.0 - 86_400.0,
                packages: 299,
            }),
            ..Default::default()
        };
        for i in 0..20 {
            u.pending.push(Update {
                name: format!("lib{i:02}"),
                old: "1.0-1".into(),
                new: "1.1-1".into(),
                big: i == 15,
                aur: i == 17,
                ..Default::default()
            });
        }
        let rows = update_rows(&u, UpdateGroup::Changed);
        assert_eq!(rows.len(), UPDATES_SHOWN + 1);
        assert_eq!(
            (rows[0].name.as_str(), rows[0].detail.as_str()),
            ("lib15", "big jump")
        );
        assert_eq!(
            (rows[1].name.as_str(), rows[1].detail.as_str()),
            ("lib17", "AUR")
        );
        assert_eq!(rows[2].name, "lib00");
        assert_eq!(rows[12].name, "8 more");
        // One over is listed, not folded into "1 more".
        u.pending.truncate(UPDATES_SHOWN + 1);
        assert_eq!(
            update_rows(&u, UpdateGroup::Changed).len(),
            UPDATES_SHOWN + 1
        );

        u.errors = vec!["curl failed".into()];
        let facts = update_facts(&u, 1_000_000.0 + 7200.0);
        let said: Vec<(&str, &str)> = facts
            .iter()
            .map(|r| (r.name.as_str(), r.right.as_str()))
            .collect();
        assert_eq!(
            said,
            [
                ("Arch news", "none since your last update"),
                ("Config files to merge", "none"),
                ("Last update", "1d 2h ago, 299 packages"),
                ("Security fixes", "not checked"),
                ("Last check", "2h 0m ago"),
            ]
        );
        assert_eq!(facts[4].right_class, "caution");
    }

    #[test]
    fn security_row_reports_coverage_gaps_and_exploited() {
        use rh_core::security::{Checked, Exploited, Fixes};
        let sec = Checked {
            at: 10.0,
            packages: vec![Fixes {
                name: "google-chrome".into(),
                old: "158-1".into(),
                new: "159-1".into(),
                debian_behind: Some("156.0.8078.159".into()),
                ..Default::default()
            }],
            unknown: vec!["serein-bin".into()],
            unchecked: vec!["curl".into()],
            ..Default::default()
        };
        let row = security_row(&sec);
        assert_eq!(row.right, "none known");
        assert!(row.detail.contains("no data for 1"), "{}", row.detail);
        assert!(row.detail.contains("Debian behind on 1"), "{}", row.detail);
        assert!(row.detail.contains("1 not checked"), "{}", row.detail);
        assert!(row
            .tip
            .contains("Debian is behind on google-chrome (sid 156.0.8078.159)"));

        let stale = Checked {
            at: 10.0,
            unchecked: vec!["curl".into(), "openssl".into()],
            ..Default::default()
        };
        let srow = security_row(&stale);
        assert_eq!(srow.right, "not checked");
        assert_eq!(srow.detail, "2 pending");

        let mut hit = sec;
        hit.packages[0].exploited.push(Exploited {
            cve: "CVE-2026-1".into(),
            added: "2026-12-20".into(),
            what: "Test exploit".into(),
        });
        let hrow = security_row(&hit);
        assert_eq!(hrow.right, "1 exploited");
        assert_eq!(hrow.right_class, "stop");
        assert!(hrow.tip.contains("Debian is behind on google-chrome"));
    }

    #[test]
    fn network_charts_the_busier_direction() {
        assert_eq!(busier(&[1.0, 5.0, 2.0], &[3.0, 1.0]), vec![5.0, 2.0]);
    }

    #[test]
    fn stable_reason_order_keeps_open_rows_in_place_and_drops_cleared_ones() {
        // Initial open sorts lit first, then acked.
        let init = stable_reason_order(&[], &["a", "b"], &["c"]);
        assert_eq!(init, vec!["a", "b", "c"]);

        // Acknowledging "a" while open keeps it in position 0 instead of jumping below "b".
        let after_ack = stable_reason_order(&init, &["b"], &["a", "c"]);
        assert_eq!(after_ack, vec!["a", "b", "c"]);

        // Cleared keys disappear and newly arrived reasons append at the end (lit then acked).
        let after_change = stable_reason_order(&after_ack, &["b", "d"], &["c", "e"]);
        assert_eq!(after_change, vec!["b", "c", "d", "e"]);

        // Reopening with cleared `prev` re-sorts lit first, then acked.
        let reopened = stable_reason_order(&[], &["b", "d"], &["c", "e"]);
        assert_eq!(reopened, vec!["b", "d", "c", "e"]);
    }

    #[test]
    #[ignore = "requires an isolated display (xvfb-run / broadway)"]
    fn drawer_audit_fits_width_and_font_floor() {
        if gtk::init().is_err() {
            return;
        }
        let app = gtk::Application::new(None::<&str>, gtk::gio::ApplicationFlags::NON_UNIQUE);
        let _ = app.register(None::<&gtk::gio::Cancellable>);
        let ctx = glib::MainContext::default();
        let pump = |ms: u64| {
            let done = std::rc::Rc::new(std::cell::Cell::new(false));
            let d = done.clone();
            glib::timeout_add_local_once(Duration::from_millis(ms), move || d.set(true));
            while !done.get() {
                ctx.iteration(true);
            }
        };
        let Some(display) = gdk::Display::default() else {
            return;
        };
        for (scale_name, scale, is_large) in [
            ("default", bar_anchor::config::Scale::Default, false),
            ("large", bar_anchor::config::Scale::Large, true),
        ] {
            let bcfg = bar_anchor::config::Config {
                scale,
                ..bar_anchor::config::Config::default()
            };
            let prov = gtk::CssProvider::new();
            if is_large {
                prov.load_from_string(&bar_anchor::look::base_css_for(&bcfg));
                gtk::style_context_add_provider_for_display(
                    &display,
                    &prov,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 5,
                );
            }
            let b = Board::new(&app);
            if is_large {
                b.shell.window().add_css_class("scale-large");
            }
            b.shell.window().present();
            let base_w = b.cfg.borrow().drawer.width;
            let cap = bcfg.effective_width(base_w).round() as i32;
            let floor = bar_anchor::kit::DEFAULT_FONT_FLOOR_PX * scale.factor();
            for tab in b.built_tabs.clone() {
                b.select(tab);
                pump(40);
                let ctx_name = format!("{scale_name}/{tab}");
                bar_anchor::kit::assert_width_fit(&b.panel, cap, &ctx_name);
                bar_anchor::kit::assert_font_floor(&b.panel, floor, &ctx_name);
            }
            b.shell.window().destroy();
            if is_large {
                gtk::style_context_remove_provider_for_display(&display, &prov);
            }
        }
    }
}
