//! Tier 5 Open Mode desktop window: Fleet Operations & Storage.

use crate::draw::{Ink, SharedInk};
use crate::widgets::status;
use crate::window_fleet::FleetView;
use crate::window_snapshots::SnapshotsView;
use crate::window_storage::StorageView;
use bar_anchor::boot;
use bar_anchor::control::{self, Claim};
use bar_anchor::keys::{self, Nav, NavKeys, Press};
use bar_anchor::link::{self, Link};
use bar_anchor::widgets::{label, set_status, Notice, Status, Tabs, Tone};
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use rh_core::background::output_within;
use rh_core::model::{Level, Snapshot};
use rh_core::paths;
use rh_core::preflight::MaintenancePreflight;
use rh_core::protocol::{Event, Request, SubKind};
use rh_core::smart::SmartHistory;
use rh_core::snapper::{SnapDiffItem, SnapperReport};
use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

const APP_CSS: &str = include_str!("style.css");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Fleet,
    Snapshots,
    Storage,
}

impl View {
    pub const ALL: [(View, &'static str); 3] = [
        (View::Fleet, "Fleet Maintenance"),
        (View::Snapshots, "Snapshots & Rollback"),
        (View::Storage, "Storage & Write-Amp"),
    ];

    pub fn from_str(s: &str) -> Option<View> {
        match s {
            "fleet" => Some(View::Fleet),
            "snapshots" => Some(View::Snapshots),
            "storage" => Some(View::Storage),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            View::Fleet => "fleet",
            View::Snapshots => "snapshots",
            View::Storage => "storage",
        }
    }
}

pub enum WinMsg {
    Link(Link<Event>),
    Control(serde_json::Value),
    SelectHost(Option<String>),
    Refresh,
    Flash(String, Tone),
    RemoteSnap {
        host: String,
        gen: u64,
        res: Result<Box<Snapshot>, String>,
    },
    Preflight(Result<MaintenancePreflight, String>),
    SmartHistory {
        host: Option<String>,
        gen: u64,
        res: Result<SmartHistory, String>,
    },
    SnapshotsReport(Result<SnapperReport, String>),
    SnapshotDiff {
        key: String,
        res: Result<Vec<SnapDiffItem>, String>,
    },
    ActionDone {
        label: String,
        res: Result<String, String>,
        refresh_fleet: bool,
        refresh_snaps: bool,
        refresh_storage: bool,
    },
}

/// Runs a bounded command cleanly off the GTK main thread.
pub(crate) fn run_cmd(prog: &str, args: &[&str], timeout_secs: u64) -> Result<String, String> {
    let mut cmd = Command::new(prog);
    cmd.args(args);
    let out = output_within(&mut cmd, Duration::from_secs(timeout_secs))
        .map_err(|e| format!("{prog}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        let why = if !stderr.is_empty() {
            stderr
        } else if !stdout.trim().is_empty() {
            stdout.trim().lines().next_back().unwrap_or("").to_string()
        } else {
            out.status.to_string()
        };
        return Err(rh_core::printable(&why));
    }
    Ok(stdout)
}

/// Launches a command detached from this window and reaps it on a helper thread.
pub(crate) fn spawn_detached(prog: &str, args: &[String]) -> Result<(), String> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub(crate) fn spawn_blocking_msg(
    tx: &async_channel::Sender<WinMsg>,
    f: impl FnOnce() -> WinMsg + Send + 'static,
) {
    let tx = tx.clone();
    gio::spawn_blocking(move || {
        let msg = f();
        let _ = tx.send_blocking(msg);
    });
}

fn subscribe_remote_board() -> std::io::Result<Box<dyn BufRead + Send>> {
    let s = rh_core::protocol::subscribe_raw_stream(SubKind::RemoteBoard)
        .map_err(std::io::Error::other)?;
    Ok(Box::new(BufReader::new(s)))
}

struct WinState {
    window: gtk::ApplicationWindow,
    lens: gtk::DrawingArea,
    chip: gtk::Label,
    tabs: Tabs<View>,
    notice: Notice,
    stack: gtk::Stack,
    refresh_btn: gtk::Button,
    fleet: Rc<FleetView>,
    snapshots: Rc<SnapshotsView>,
    storage: Rc<StorageView>,
    ink: SharedInk,
    view: Cell<View>,
    online: Cell<bool>,
    local_snap: RefCell<Option<Snapshot>>,
    focused_host: RefCell<Option<String>>,
    remote_snap: RefCell<Option<Snapshot>>,
    remote_err: RefCell<Option<String>>,
    remote_gen: Cell<u64>,
    preflight: RefCell<Option<MaintenancePreflight>>,
    preflight_err: RefCell<Option<String>>,
    snaps_report: RefCell<Option<SnapperReport>>,
    snaps_err: RefCell<Option<String>>,
    snaps_loaded: Cell<bool>,
    smart_hist: RefCell<Option<SmartHistory>>,
    smart_err: RefCell<Option<String>>,
    smart_gen: Cell<u64>,
    tx: async_channel::Sender<WinMsg>,
}

impl WinState {
    fn refresh_ink(&self) {
        self.ink.set(Some(Ink::of(&self.window)));
    }

    fn update_header(&self) {
        let local = self.local_snap.borrow();
        let (st, text) = match local.as_ref() {
            _ if !self.online.get() => (Status::Idle, "offline".to_string()),
            Some(s) => {
                let n = s.lamp.reasons.len();
                let label = match s.lamp.level {
                    _ if s.lamp.blind => "unknown".into(),
                    Level::Calm => "calm".into(),
                    Level::HeadsUp => format!("{n} heads-up"),
                    Level::Act => "needs you".into(),
                };
                (status(s.lamp.level), label)
            }
            None => (Status::Idle, "connecting".into()),
        };
        set_status(&self.lens, st);
        set_status(&self.chip, st);
        self.chip.set_text(&text);
        self.lens.queue_draw();
    }

    fn render_active(&self) {
        self.refresh_ink();
        self.update_header();
        let online = self.online.get();
        let local = self.local_snap.borrow();
        let remotes = local.as_ref().map(|s| s.remotes.as_slice()).unwrap_or(&[]);
        let focused = self.focused_host.borrow();
        let rsnap = self.remote_snap.borrow();
        let rerr = self.remote_err.borrow();
        match self.view.get() {
            View::Fleet => self.fleet.render(
                local.as_ref(),
                remotes,
                focused.as_deref(),
                rsnap.as_ref(),
                rerr.as_deref(),
                self.preflight.borrow().as_ref(),
                self.preflight_err.borrow().as_deref(),
                online,
            ),
            View::Snapshots => self.snapshots.render(
                self.snaps_report.borrow().as_ref(),
                self.snaps_err.borrow().as_deref(),
                online,
            ),
            View::Storage => self.storage.render(
                local.as_ref(),
                remotes,
                focused.as_deref(),
                rsnap.as_ref(),
                self.smart_hist.borrow().as_ref(),
                self.smart_err.borrow().as_deref(),
                online,
            ),
        }
    }

    fn fetch_preflight(&self) {
        let tx = self.tx.clone();
        let rh = paths::rh().to_string_lossy().into_owned();
        spawn_blocking_msg(&tx, move || {
            let mut cmd = Command::new(&rh);
            cmd.args(["preflight", "--json"]);
            let res = output_within(&mut cmd, Duration::from_secs(10))
                .map_err(|e| format!("rh preflight: {e}"))
                .and_then(|out| {
                    if out.stdout.is_empty() {
                        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
                    }
                    serde_json::from_slice::<MaintenancePreflight>(&out.stdout)
                        .map_err(|e| format!("invalid preflight JSON: {e}"))
                });
            WinMsg::Preflight(res)
        });
    }

    fn fetch_snapshots(&self) {
        self.snaps_loaded.set(true);
        let tx = self.tx.clone();
        let rh = paths::rh().to_string_lossy().into_owned();
        spawn_blocking_msg(&tx, move || {
            let res = run_cmd(&rh, &["snapshots", "list", "--json"], 30).and_then(|raw| {
                serde_json::from_str::<SnapperReport>(&raw)
                    .map_err(|e| format!("invalid snapshots JSON: {e}"))
            });
            WinMsg::SnapshotsReport(res)
        });
    }

    fn fetch_remote_snap(&self, host: String) {
        let gen = self.remote_gen.get().wrapping_add(1);
        self.remote_gen.set(gen);
        let tx = self.tx.clone();
        spawn_blocking_msg(&tx, move || {
            let res = rh_core::protocol::request_within(
                &Request::Snapshot {
                    full: true,
                    host: Some(host.clone()),
                },
                Duration::from_secs(10),
            )
            .map_err(|e| e.to_string())
            .and_then(|r| {
                if !r.ok {
                    return Err(r.error.unwrap_or_else(|| "remote snapshot failed".into()));
                }
                r.snapshot.ok_or_else(|| "remote snapshot empty".into())
            });
            WinMsg::RemoteSnap { host, gen, res }
        });
    }

    fn fetch_smart_history(&self, host: Option<String>) {
        let gen = self.smart_gen.get().wrapping_add(1);
        self.smart_gen.set(gen);
        let tx = self.tx.clone();
        spawn_blocking_msg(&tx, move || {
            let res = rh_core::protocol::request_within(
                &Request::SmartHistory { host: host.clone() },
                Duration::from_secs(10),
            )
            .map_err(|e| e.to_string())
            .and_then(|r| {
                if !r.ok {
                    return Err(r.error.unwrap_or_else(|| "smart history failed".into()));
                }
                Ok(r.smart_history.unwrap_or_default())
            });
            WinMsg::SmartHistory { host, gen, res }
        });
    }

    fn select_view(&self, v: View) {
        self.view.set(v);
        self.tabs.select(v);
        self.stack.set_visible_child_name(v.as_str());
        match v {
            View::Fleet => {
                if self.preflight.borrow().is_none() && self.online.get() {
                    self.fetch_preflight();
                }
            }
            View::Snapshots => {
                if !self.snaps_loaded.get() {
                    self.fetch_snapshots();
                }
            }
            View::Storage => {
                if self.smart_hist.borrow().is_none() && self.online.get() {
                    self.fetch_smart_history(self.focused_host.borrow().clone());
                }
            }
        }
        self.render_active();
    }

    fn select_host(&self, host: Option<String>) {
        if *self.focused_host.borrow() == host {
            return;
        }
        *self.focused_host.borrow_mut() = host.clone();
        *self.remote_snap.borrow_mut() = None;
        *self.remote_err.borrow_mut() = None;
        *self.smart_hist.borrow_mut() = None;
        *self.smart_err.borrow_mut() = None;
        if let Some(h) = host.clone() {
            if self.online.get() {
                self.fetch_remote_snap(h);
            }
        }
        if self.online.get() {
            self.fetch_smart_history(host);
        }
        self.render_active();
    }

    fn cycle_host(&self, step: i32) {
        let mut hosts: Vec<Option<String>> = vec![None];
        if let Some(local) = self.local_snap.borrow().as_ref() {
            for r in &local.remotes {
                if r.online && r.inspectable {
                    hosts.push(Some(r.name.clone()));
                }
            }
        }
        if hosts.len() <= 1 {
            return;
        }
        let cur = hosts
            .iter()
            .position(|h| h == &*self.focused_host.borrow())
            .unwrap_or(0) as i32;
        let next = (cur + step).rem_euclid(hosts.len() as i32) as usize;
        self.select_host(hosts[next].clone());
    }

    fn refresh_all(&self) {
        if self.online.get() {
            self.fetch_preflight();
            if let Some(h) = self.focused_host.borrow().clone() {
                self.fetch_remote_snap(h);
            }
            self.fetch_smart_history(self.focused_host.borrow().clone());
        }
        if self.view.get() == View::Snapshots || self.snaps_loaded.get() {
            self.fetch_snapshots();
        }
    }

    fn handle(&self, msg: WinMsg) {
        match msg {
            WinMsg::Link(Link::Up) => {
                self.online.set(true);
                self.refresh_btn.set_sensitive(true);
                self.notice.set_offline(None);
                self.window.remove_css_class("stale-data");
                self.refresh_all();
                self.render_active();
            }
            WinMsg::Link(Link::Down) => {
                self.online.set(false);
                self.refresh_btn.set_sensitive(false);
                self.notice
                    .set_offline(Some("Roundhouse daemon is offline; showing last readings."));
                self.window.add_css_class("stale-data");
                self.render_active();
            }
            WinMsg::Link(Link::Event(Event::Snapshot { snapshot, .. })) => {
                *self.local_snap.borrow_mut() = Some(*snapshot);
                if !self.online.get() {
                    self.online.set(true);
                    self.refresh_btn.set_sensitive(true);
                    self.notice.set_offline(None);
                    self.window.remove_css_class("stale-data");
                }
                // Only re-render live tabs on 1s ticks; snapshots view stays steady.
                if self.view.get() != View::Snapshots {
                    self.render_active();
                } else {
                    self.update_header();
                }
            }
            WinMsg::Link(Link::Event(_)) => {}
            WinMsg::Control(v) => {
                if let Some(vs) = v.get("view").and_then(serde_json::Value::as_str) {
                    if let Some(view) = View::from_str(vs) {
                        self.select_view(view);
                    }
                }
                if let Some(h) = v.get("host").and_then(serde_json::Value::as_str) {
                    self.select_host(Some(h.to_string()));
                }
                self.window.present();
            }
            WinMsg::SelectHost(h) => self.select_host(h),
            WinMsg::Refresh => {
                self.refresh_all();
                self.notice
                    .flash("Refreshing...", Tone::Info, Duration::from_secs(2));
            }
            WinMsg::Flash(text, tone) => {
                let dur = if tone == Tone::Error {
                    Duration::from_secs(8)
                } else {
                    Duration::from_secs(4)
                };
                self.notice.flash(&text, tone, dur);
            }
            WinMsg::RemoteSnap { host, gen, res } => {
                if gen != self.remote_gen.get()
                    || self.focused_host.borrow().as_deref() != Some(&host)
                {
                    return;
                }
                match res {
                    Ok(s) => {
                        *self.remote_snap.borrow_mut() = Some(*s);
                        *self.remote_err.borrow_mut() = None;
                    }
                    Err(e) => {
                        *self.remote_err.borrow_mut() = Some(e);
                    }
                }
                self.render_active();
            }
            WinMsg::Preflight(res) => {
                match res {
                    Ok(p) => {
                        *self.preflight.borrow_mut() = Some(p);
                        *self.preflight_err.borrow_mut() = None;
                    }
                    Err(e) => {
                        *self.preflight_err.borrow_mut() = Some(e);
                    }
                }
                if self.view.get() == View::Fleet {
                    self.render_active();
                }
            }
            WinMsg::SmartHistory { host, gen, res } => {
                if gen != self.smart_gen.get() || *self.focused_host.borrow() != host {
                    return;
                }
                match res {
                    Ok(h) => {
                        *self.smart_hist.borrow_mut() = Some(h);
                        *self.smart_err.borrow_mut() = None;
                    }
                    Err(e) => {
                        *self.smart_err.borrow_mut() = Some(e);
                    }
                }
                if self.view.get() == View::Storage {
                    self.render_active();
                }
            }
            WinMsg::SnapshotsReport(res) => {
                match res {
                    Ok(r) => {
                        *self.snaps_report.borrow_mut() = Some(r);
                        *self.snaps_err.borrow_mut() = None;
                    }
                    Err(e) => {
                        *self.snaps_err.borrow_mut() = Some(e);
                    }
                }
                if self.view.get() == View::Snapshots {
                    self.render_active();
                }
            }
            WinMsg::SnapshotDiff { key, res } => {
                self.snapshots.set_diff(key, res);
                if self.view.get() == View::Snapshots {
                    self.render_active();
                }
            }
            WinMsg::ActionDone {
                label: what,
                res,
                refresh_fleet,
                refresh_snaps,
                refresh_storage,
            } => {
                match res {
                    Ok(msg) => {
                        let txt = if msg.trim().is_empty() {
                            format!("{what} done.")
                        } else {
                            msg.trim().lines().next().unwrap_or("Done.").to_string()
                        };
                        self.notice.flash(&txt, Tone::Info, Duration::from_secs(4));
                    }
                    Err(e) => {
                        self.notice.flash(
                            &format!("{what} failed: {e}"),
                            Tone::Error,
                            Duration::from_secs(8),
                        );
                    }
                }
                if refresh_fleet {
                    self.fetch_preflight();
                }
                if refresh_snaps {
                    self.fetch_snapshots();
                }
                if refresh_storage {
                    self.fetch_smart_history(self.focused_host.borrow().clone());
                }
                self.render_active();
            }
        }
    }
}

pub fn main(initial_view: Option<String>, initial_host: Option<String>) -> glib::ExitCode {
    let view = initial_view
        .as_deref()
        .and_then(View::from_str)
        .unwrap_or(View::Fleet);
    let sock = paths::window_socket_path();
    let lock = paths::window_lock_path();
    let server = match control::claim(&sock, &lock) {
        Ok(Claim::Taken) => {
            let code = control::hand_over(
                &sock,
                &serde_json::json!({
                    "cmd": "present",
                    "view": view.as_str(),
                    "host": initial_host,
                }),
            );
            return glib::ExitCode::from(code as u8);
        }
        Ok(Claim::Ours(s)) => s,
        Err(e) => {
            eprintln!("rh-board: cannot claim window lock: {e}");
            return glib::ExitCode::FAILURE;
        }
    };

    let (tx, rx) = async_channel::unbounded::<WinMsg>();
    let ctl_tx = tx.clone();
    server.serve(move |cmd: serde_json::Value| ctl_tx.send_blocking(WinMsg::Control(cmd)).is_ok());

    let app = boot::application("io.github.nathanielinman.Roundhouse.Window");
    let server_view = view;
    let server_host = initial_host;
    let rx = RefCell::new(Some(rx));
    boot::on_activate_once(&app, move |app| {
        let Some(rx) = rx.borrow_mut().take() else {
            return;
        };
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Roundhouse - Fleet Operations & Storage")
            .default_width(1280)
            .default_height(820)
            .build();
        window.add_css_class("rh-window");
        bar_anchor::look::install(&window, "roundhouse", APP_CSS, Some(paths::style_file()));

        let ink: SharedInk = Rc::new(Cell::new(Some(Ink::of(&window))));

        let shell = gtk::Box::new(gtk::Orientation::Vertical, 0);
        shell.set_hexpand(true);
        shell.set_vexpand(true);

        // Top .k-rail bar.
        let top_rail = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        top_rail.add_css_class("k-rail");
        top_rail.add_css_class("rh-topbar");

        let lens = gtk::DrawingArea::new();
        lens.set_content_width(16);
        lens.set_content_height(16);
        lens.set_valign(gtk::Align::Center);
        lens.add_css_class("lamp");
        lens.add_css_class("lens");
        lens.add_css_class("idle");
        lens.set_draw_func(|area, cr, w, h| {
            let c = area.color();
            let (r, g, b) = (c.red() as f64, c.green() as f64, c.blue() as f64);
            let cx = w as f64 * 0.5;
            let cy = h as f64 * 0.5;
            cr.set_line_width(1.2);
            cr.set_source_rgba(r, g, b, 0.35);
            cr.arc(cx, cy, 6.6, 0.0, std::f64::consts::TAU);
            let _ = cr.stroke();
            cr.set_source_rgba(r, g, b, 0.68);
            cr.arc(cx, cy, 4.2, 0.0, std::f64::consts::TAU);
            let _ = cr.stroke();
            cr.set_source_rgba(r, g, b, 0.98);
            cr.arc(cx, cy, 2.2, 0.0, std::f64::consts::TAU);
            let _ = cr.fill();
        });
        top_rail.append(&lens);

        let brand = label("ROUNDHOUSE", &["brand"]);
        brand.set_valign(gtk::Align::Center);
        top_rail.append(&brand);

        let ops_badge = bar_anchor::kit::badge("FLEET OPS", Some(Status::Frost));
        ops_badge.set_valign(gtk::Align::Center);
        top_rail.append(&ops_badge);

        let tabs = Tabs::new(&View::ALL, false);
        tabs.widget().set_hexpand(true);
        tabs.widget().set_halign(gtk::Align::Center);
        top_rail.append(tabs.widget());

        let chip = label("connecting", &["chip", "idle"]);
        chip.set_valign(gtk::Align::Center);
        top_rail.append(&chip);

        let refresh_btn = gtk::Button::with_label("Refresh");
        refresh_btn.add_css_class("flat-chip");
        refresh_btn.add_css_class("k-mini");
        refresh_btn.set_focus_on_click(false);
        refresh_btn.set_valign(gtk::Align::Center);
        {
            let tx = tx.clone();
            refresh_btn.connect_clicked(move |_| {
                let _ = tx.send_blocking(WinMsg::Refresh);
            });
        }
        top_rail.append(&refresh_btn);
        shell.append(&top_rail);

        let notice = Notice::new();
        notice.widget().add_css_class("rh-notice");
        shell.append(notice.widget());

        let fleet = FleetView::new(tx.clone());
        let snapshots = SnapshotsView::new(ink.clone(), tx.clone());
        let storage = StorageView::new(ink.clone(), tx.clone());

        let stack = gtk::Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        stack.add_named(&fleet.root, Some(View::Fleet.as_str()));
        stack.add_named(&snapshots.root, Some(View::Snapshots.as_str()));
        stack.add_named(&storage.root, Some(View::Storage.as_str()));
        shell.append(&stack);

        let bottom_rail = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bottom_rail.add_css_class("k-rail");
        bottom_rail.add_css_class("rh-bottombar");
        let hints = bar_anchor::kit::footer_hints(&[
            ("1-3", "views"),
            ("[ ]", "host"),
            ("r", "refresh"),
            ("/", "search"),
            ("Esc", "close"),
        ]);
        bottom_rail.append(&hints);
        shell.append(&bottom_rail);

        window.set_child(Some(&shell));

        let state = Rc::new(WinState {
            window: window.clone(),
            lens,
            chip,
            tabs: tabs.clone(),
            notice,
            stack,
            refresh_btn,
            fleet,
            snapshots,
            storage,
            ink,
            view: Cell::new(server_view),
            online: Cell::new(false),
            local_snap: RefCell::new(None),
            focused_host: RefCell::new(server_host),
            remote_snap: RefCell::new(None),
            remote_err: RefCell::new(None),
            remote_gen: Cell::new(0),
            preflight: RefCell::new(None),
            preflight_err: RefCell::new(None),
            snaps_report: RefCell::new(None),
            snaps_err: RefCell::new(None),
            snaps_loaded: Cell::new(false),
            smart_hist: RefCell::new(None),
            smart_err: RefCell::new(None),
            smart_gen: Cell::new(0),
            tx: tx.clone(),
        });

        {
            let st = state.clone();
            tabs.connect_selected(move |v| st.select_view(v));
        }

        let keys_guard = {
            let st = state.clone();
            let win = window.clone();
            keys::attach(&window, move |press: Press| {
                if press.yields_enter(&win) {
                    return glib::Propagation::Proceed;
                }
                let nav = press.nav(NavKeys {
                    tabs: 3,
                    ..NavKeys::default()
                });
                match nav {
                    Some(Nav::Close | Nav::Back) => {
                        let cleared = match st.view.get() {
                            View::Fleet => st.fleet.clear_search(),
                            View::Snapshots => st.snapshots.clear_search(),
                            View::Storage => st.storage.clear_search(),
                        };
                        if cleared {
                            st.render_active();
                        } else {
                            st.window.close();
                        }
                        glib::Propagation::Stop
                    }
                    Some(Nav::Tab(i)) => {
                        if let Some((v, _)) = View::ALL.get(i) {
                            st.select_view(*v);
                        }
                        glib::Propagation::Stop
                    }
                    Some(Nav::NextTab) => {
                        let cur = View::ALL
                            .iter()
                            .position(|(v, _)| *v == st.view.get())
                            .unwrap_or(0);
                        st.select_view(View::ALL[(cur + 1) % View::ALL.len()].0);
                        glib::Propagation::Stop
                    }
                    Some(Nav::PrevTab) => {
                        let cur = View::ALL
                            .iter()
                            .position(|(v, _)| *v == st.view.get())
                            .unwrap_or(0);
                        st.select_view(View::ALL[(cur + View::ALL.len() - 1) % View::ALL.len()].0);
                        glib::Propagation::Stop
                    }
                    Some(Nav::Filter) => {
                        let _ = match st.view.get() {
                            View::Fleet => st.fleet.focus_search(),
                            View::Snapshots => st.snapshots.focus_search(),
                            View::Storage => st.storage.focus_search(),
                        };
                        glib::Propagation::Stop
                    }
                    None if press.fresh => match (press.key, press.letter()) {
                        (gdk::Key::bracketleft, _) => {
                            st.cycle_host(-1);
                            glib::Propagation::Stop
                        }
                        (gdk::Key::bracketright, _) => {
                            st.cycle_host(1);
                            glib::Propagation::Stop
                        }
                        (_, Some('r')) if !press.shift() => {
                            st.refresh_all();
                            st.notice
                                .flash("Refreshing...", Tone::Info, Duration::from_secs(2));
                            glib::Propagation::Stop
                        }
                        _ => glib::Propagation::Proceed,
                    },
                    None => glib::Propagation::Proceed,
                }
            })
        };

        let link_tx = tx.clone();
        link::follow(
            "rh-window",
            subscribe_remote_board,
            |line| serde_json::from_str::<Event>(line).ok(),
            move |l| link_tx.send_blocking(WinMsg::Link(l)).is_ok(),
        );

        state.select_view(server_view);
        if state.focused_host.borrow().is_some() {
            state.fetch_remote_snap(state.focused_host.borrow().clone().unwrap());
        }
        window.present();

        let st = state.clone();
        glib::spawn_future_local(async move {
            let _keep = keys_guard;
            let mut pending: Vec<WinMsg> = Vec::new();
            while let Ok(first) = rx.recv().await {
                pending.push(first);
                while let Ok(next) = rx.try_recv() {
                    let coalesce = matches!(
                        (pending.last(), &next),
                        (
                            Some(WinMsg::Link(Link::Event(Event::Snapshot { .. }))),
                            WinMsg::Link(Link::Event(Event::Snapshot { .. })),
                        )
                    );
                    if coalesce {
                        *pending.last_mut().unwrap() = next;
                    } else {
                        pending.push(next);
                    }
                }
                for msg in pending.drain(..) {
                    st.handle(msg);
                }
            }
        });
    });
    app.run_with_args::<&str>(&[])
}

#[cfg(test)]
mod tests {
    use super::APP_CSS;

    #[test]
    fn stylesheet_follows_design_language_tokens() {
        assert_eq!(
            bar_anchor::kit::has_hex_color(APP_CSS),
            None,
            "APP_CSS must use @ba_* tokens, never hex colors"
        );
        for (i, line) in APP_CSS.lines().enumerate() {
            for decl in line.split(['{', '}', ';']) {
                let d = decl.trim().to_ascii_lowercase();
                if let Some(val) = d.strip_prefix("background").map(str::trim_start) {
                    assert!(
                        !val.contains("@ba_ink"),
                        "line {} uses @ba_ink as a background: {decl}",
                        i + 1
                    );
                }
                if let Some(val) = d.strip_prefix("font-size:").map(str::trim) {
                    assert!(
                        !val.contains("px"),
                        "line {} uses px font-size instead of em: {decl}",
                        i + 1
                    );
                }
            }
        }
    }
}
