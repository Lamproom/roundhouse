//! Storage Growth & Write-Amp Attribution (Tier 5 Open Mode tab 3).

use crate::draw::{Ink, SharedInk};
use crate::widgets::set_css_class;
use crate::window::{run_cmd, spawn_blocking_msg, spawn_detached, WinMsg};
use bar_anchor::kit::{badge, card, ellipsized, fold, heading, kv, scroll_body, wrapped, Emphasis};
use bar_anchor::widgets::{label, Status, Tone};
use gtk::prelude::*;
use rh_core::human;
use rh_core::model::{DriveHealth, RemoteHost, Snapshot};
use rh_core::smart::{daily_deltas, SmartHistory, SmartSample};
use std::cell::RefCell;
use std::rc::Rc;

pub struct StorageView {
    pub root: gtk::Box,
    body: gtk::Box,
    search_entry: RefCell<Option<gtk::Entry>>,
    query: RefCell<String>,
    ink: SharedInk,
    tx: async_channel::Sender<WinMsg>,
}

impl StorageView {
    pub fn new(ink: SharedInk, tx: async_channel::Sender<WinMsg>) -> Rc<StorageView> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.set_hexpand(true);
        root.set_vexpand(true);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.add_css_class("rh-workspace");
        body.set_hexpand(true);
        let (overlay, _scroll) = scroll_body(&body);
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        root.append(&overlay);

        Rc::new(StorageView {
            root,
            body,
            search_entry: RefCell::new(None),
            query: RefCell::new(String::new()),
            ink,
            tx,
        })
    }

    pub fn focus_search(&self) -> bool {
        if let Some(e) = self.search_entry.borrow().as_ref() {
            e.grab_focus();
            true
        } else {
            false
        }
    }

    pub fn clear_search(&self) -> bool {
        if let Some(e) = self.search_entry.borrow().as_ref() {
            if !e.text().is_empty() {
                e.set_text("");
                *self.query.borrow_mut() = String::new();
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        self: &Rc<Self>,
        local: Option<&Snapshot>,
        remotes: &[RemoteHost],
        focused_host: Option<&str>,
        remote_snap: Option<&Snapshot>,
        smart_history: Option<&SmartHistory>,
        smart_err: Option<&str>,
        online: bool,
    ) {
        let prev_focus = self
            .search_entry
            .borrow()
            .as_ref()
            .is_some_and(|e| e.has_focus());
        let saved_query = self.query.borrow().clone();
        *self.search_entry.borrow_mut() = None;
        bar_anchor::widgets::clear(&self.body);

        let is_local = focused_host.is_none();
        let snap = if is_local { local } else { remote_snap };

        // Host selector pill strip.
        let strip = bar_anchor::kit::WrapBox::new(6, 6);
        strip.add_css_class("fleet-strip");
        let local_name = local
            .map(|s| s.host.name.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("local");
        let lp = pill_button(local_name, is_local, true);
        {
            let tx = self.tx.clone();
            lp.connect_clicked(move |_| {
                let _ = tx.send_blocking(WinMsg::SelectHost(None));
            });
        }
        strip.append(&lp);
        for r in remotes.iter().filter(|r| r.inspectable && r.online) {
            let p = pill_button(&r.name, focused_host == Some(r.name.as_str()), true);
            let tx = self.tx.clone();
            let name = r.name.clone();
            p.connect_clicked(move |_| {
                let _ = tx.send_blocking(WinMsg::SelectHost(Some(name.clone())));
            });
            strip.append(&p);
        }
        self.body.append(&strip);

        // Drive Endurance & Daily Write Chart section.
        let drives_hdr = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let d_title = label("NVME / SATA ENDURANCE & TBW", &["k-label", "k-micro"]);
        d_title.set_hexpand(true);
        d_title.set_xalign(0.0);
        drives_hdr.append(&d_title);
        if is_local {
            let check_btn = gtk::Button::with_label("Check SMART now");
            check_btn.add_css_class("flat-chip");
            check_btn.add_css_class("k-mini");
            check_btn.set_sensitive(online);
            let tx = self.tx.clone();
            check_btn.connect_clicked(move |b| {
                b.set_sensitive(false);
                let tx = tx.clone();
                let rh = rh_core::paths::rh().to_string_lossy().into_owned();
                spawn_blocking_msg(&tx, move || {
                    let res = run_cmd(&rh, &["smart", "check"], 60);
                    WinMsg::ActionDone {
                        label: "SMART check".into(),
                        res,
                        refresh_fleet: false,
                        refresh_snaps: false,
                        refresh_storage: true,
                    }
                });
            });
            drives_hdr.append(&check_btn);
        }
        self.body.append(&drives_hdr);

        if let Some(err) = smart_err {
            let c = card(Some(Status::Caution), Emphasis::Outline);
            c.append(&wrapped(
                &format!("SMART history unavailable: {err}"),
                &["caution"],
            ));
            self.body.append(&c);
        }

        let live_drives: &[DriveHealth] = snap
            .map(|s| s.machine.health.smart.as_slice())
            .unwrap_or(&[]);
        if live_drives.is_empty() && smart_history.is_none_or(|h| h.drives.is_empty()) {
            let c = card(None, Emphasis::Quiet);
            c.append(&wrapped(
                "No SMART readings yet. Run `rh smart check` to capture drive endurance and TBW baseline.",
                &["dim"],
            ));
            self.body.append(&c);
        } else {
            let grid = gtk::Box::new(gtk::Orientation::Vertical, 10);
            let now = snap.map(|s| s.now).unwrap_or_else(rh_core::now);
            let mut seen_ids = Vec::new();
            for d in live_drives {
                if !d.id.is_empty() {
                    seen_ids.push(d.id.clone());
                }
                let series = smart_history.and_then(|h| {
                    h.drives
                        .iter()
                        .find(|s| (!d.id.is_empty() && s.id == d.id) || s.name == d.name)
                });
                let samples = series.map(|s| s.samples.as_slice()).unwrap_or(&[]);
                grid.append(&drive_card(
                    d,
                    samples,
                    smart_history,
                    now,
                    self.ink.clone(),
                ));
            }
            if let Some(hist) = smart_history {
                for s in &hist.drives {
                    if seen_ids.contains(&s.id) || live_drives.iter().any(|d| d.name == s.name) {
                        continue;
                    }
                    let latest = s.samples.last();
                    let synthetic = DriveHealth {
                        id: s.id.clone(),
                        name: s.name.clone(),
                        model: s.model.clone(),
                        bytes_written: latest.and_then(|p| p.bytes_written),
                        bytes_read: latest.and_then(|p| p.bytes_read),
                        wear: latest.and_then(|p| p.wear),
                        spare: latest.and_then(|p| p.spare),
                        temp: latest.and_then(|p| p.temp),
                        media_errors: latest.and_then(|p| p.media_errors),
                        hours: latest.and_then(|p| p.hours),
                        ..Default::default()
                    };
                    grid.append(&drive_card(
                        &synthetic,
                        &s.samples,
                        Some(hist),
                        now,
                        self.ink.clone(),
                    ));
                }
            }
            self.body.append(&grid);
        }

        // Bottom 2-column grid for local I/O writers and directory growth.
        if is_local {
            let cols = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            cols.set_homogeneous(true);
            cols.set_hexpand(true);

            // Left: I/O Writers by Cgroup / Switchyard Job.
            let io_card = card(None, Emphasis::Quiet);
            io_card.set_hexpand(true);
            io_card.append(&heading("I/O WRITERS (CGROUP / JOB)", None, None));
            let search = gtk::Entry::new();
            search.add_css_class("search");
            search.set_placeholder_text(Some("Filter apps or Switchyard jobs... (/)"));
            search.set_text(&saved_query);
            let io_list = gtk::Box::new(gtk::Orientation::Vertical, 4);
            if let Some(s) = snap {
                fill_io_rows(&io_list, s, &saved_query);
                let this = self.clone();
                let io_list_c = io_list.clone();
                let snap_c = s.clone();
                search.connect_changed(move |e| {
                    let q = e.text().to_string();
                    *this.query.borrow_mut() = q.clone();
                    fill_io_rows(&io_list_c, &snap_c, &q);
                });
            }
            io_card.append(&search);
            *self.search_entry.borrow_mut() = Some(search.clone());
            if prev_focus {
                search.grab_focus();
            }
            io_card.append(&io_list);
            cols.append(&io_card);

            // Right: Top Growing Directories.
            let g_card = card(None, Emphasis::Quiet);
            g_card.set_hexpand(true);
            let scan_btn = gtk::Button::with_label("Scan now");
            scan_btn.add_css_class("flat-chip");
            scan_btn.add_css_class("k-mini");
            scan_btn.set_sensitive(online);
            {
                let tx = self.tx.clone();
                scan_btn.connect_clicked(move |b| {
                    b.set_sensitive(false);
                    let tx = tx.clone();
                    let rh = rh_core::paths::rh().to_string_lossy().into_owned();
                    spawn_blocking_msg(&tx, move || {
                        let res = run_cmd(&rh, &["storage", "scan"], 90);
                        WinMsg::ActionDone {
                            label: "Directory scan".into(),
                            res,
                            refresh_fleet: false,
                            refresh_snaps: false,
                            refresh_storage: true,
                        }
                    });
                });
            }
            g_card.append(&heading(
                "TOP GROWING DIRECTORIES",
                Some(scan_btn.upcast_ref()),
                None,
            ));

            if let Some(growth) = snap.and_then(|s| s.storage_growth.as_ref()) {
                if growth.scanned_at > 0.0 {
                    g_card.append(&label(
                        &format!("Last scan: {}", rh_core::clock(growth.scanned_at)),
                        &["k-meta", "dim"],
                    ));
                }
                for d in &growth.dirs {
                    let plus = if d.partial { "+" } else { "" };
                    let detail = format!(
                        "{}{plus} · 24h {} · 7d {}",
                        human(d.bytes),
                        fmt_delta(d.delta_24h),
                        fmt_delta(d.delta_7d),
                    );
                    let children_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
                    let act_row = bar_anchor::kit::WrapBox::new(6, 4);
                    let open_btn = gtk::Button::with_label("Open");
                    open_btn.add_css_class("flat-chip");
                    open_btn.add_css_class("k-mini");
                    let path_c = d.path.clone();
                    let tx = self.tx.clone();
                    open_btn.connect_clicked(move |_| {
                        let res = spawn_detached("xdg-open", std::slice::from_ref(&path_c));
                        if let Err(e) = res {
                            let _ = tx.send_blocking(WinMsg::Flash(
                                format!("Could not open folder: {e}"),
                                Tone::Error,
                            ));
                        }
                    });
                    act_row.append(&open_btn);
                    if d.path == rh_core::paths::PACMAN_CACHE {
                        let clean_btn = gtk::Button::with_label("Clean packages");
                        clean_btn.add_css_class("flat-chip");
                        clean_btn.add_css_class("k-mini");
                        clean_btn.set_sensitive(online);
                        let rh = rh_core::paths::rh().to_string_lossy().into_owned();
                        let tx = self.tx.clone();
                        clean_btn.connect_clicked(move |_| {
                            let res = spawn_detached(
                                &rh,
                                &["clean".into(), "packages".into(), "--window".into()],
                            );
                            if let Err(e) = res {
                                let _ = tx.send_blocking(WinMsg::Flash(
                                    format!("Clean failed: {e}"),
                                    Tone::Error,
                                ));
                            }
                        });
                        act_row.append(&clean_btn);
                    } else if d.path.ends_with("/Trash") {
                        let clean_btn = gtk::Button::with_label("Empty trash");
                        clean_btn.add_css_class("flat-chip");
                        clean_btn.add_css_class("k-mini");
                        clean_btn.set_sensitive(online);
                        let rh = rh_core::paths::rh().to_string_lossy().into_owned();
                        let tx = self.tx.clone();
                        clean_btn.connect_clicked(move |_| {
                            let res = spawn_detached(
                                &rh,
                                &["clean".into(), "trash".into(), "--window".into()],
                            );
                            if let Err(e) = res {
                                let _ = tx.send_blocking(WinMsg::Flash(
                                    format!("Clean failed: {e}"),
                                    Tone::Error,
                                ));
                            }
                        });
                        act_row.append(&clean_btn);
                    }
                    children_box.append(&act_row);
                    for ch in &d.top_children {
                        let crow = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                        let cname = ellipsized(&ch.name, &[], gtk::pango::EllipsizeMode::End);
                        cname.set_hexpand(true);
                        cname.set_xalign(0.0);
                        crow.append(&cname);
                        let cplus = if ch.partial { "+" } else { "" };
                        let right =
                            format!("{}{cplus} ({})", human(ch.bytes), fmt_delta(ch.delta_24h));
                        let rlbl = label(&right, &["dim", "num", "k-meta"]);
                        rlbl.set_xalign(1.0);
                        crow.append(&rlbl);
                        children_box.append(&crow);
                    }
                    g_card.append(&fold(&d.label, Some(&detail), false, &children_box));
                }
            } else {
                g_card.append(&wrapped(
                    "No directory growth scan recorded yet. Click Scan now or run `rh storage scan`.",
                    &["dim"],
                ));
            }
            cols.append(&g_card);
            self.body.append(&cols);
        }
    }
}

fn drive_card(
    d: &DriveHealth,
    samples: &[SmartSample],
    hist: Option<&SmartHistory>,
    now: f64,
    ink: SharedInk,
) -> gtk::Box {
    let tone = if d.failing || d.dead || d.media_errors.unwrap_or(0) > 0 {
        Status::Stop
    } else if d.wear.unwrap_or(0.0) >= 85.0 {
        Status::Caution
    } else {
        Status::Go
    };
    let c = card(
        Some(tone),
        if tone == Status::Go {
            Emphasis::Quiet
        } else {
            Emphasis::Tint
        },
    );
    let (hist_rate, hist_7d, hist_days) = hist.map(|h| h.stats_for(&d.id, now)).unwrap_or((
        d.write_rate_day,
        d.write_delta_7d,
        d.history_days,
    ));
    let rate_txt = hist_rate
        .or(d.write_rate_day)
        .map(|r| format!("{}/day", human(r.max(0.0) as u64)))
        .unwrap_or_else(|| "collecting".into());
    let head_badge = badge(&rate_txt, Some(Status::Frost));
    head_badge.add_css_class("num");
    c.append(&heading(
        &format!(
            "{} · {}",
            d.name,
            d.model.as_deref().unwrap_or("unknown model")
        ),
        Some(head_badge.upcast_ref()),
        Some(tone),
    ));

    let temp_txt = d
        .temp
        .map(|t| format!("{t:.0} C"))
        .unwrap_or_else(|| "?".into());
    let wear_txt = d
        .wear
        .map(|w| format!("{w:.0}%"))
        .unwrap_or_else(|| "?".into());
    let spare_txt = d
        .spare
        .map(|s| format!("{s:.0}%"))
        .unwrap_or_else(|| "?".into());
    let tbw_txt = d.bytes_written.map(human).unwrap_or_else(|| "?".into());
    let w7_txt = hist_7d
        .or(d.write_delta_7d)
        .map(human)
        .unwrap_or_else(|| "-".into());
    let hrs_txt = d
        .hours
        .map(|h| format!("{h} h"))
        .unwrap_or_else(|| "?".into());
    let err_n = d.media_errors.unwrap_or(0);
    c.append(&kv(&[
        ("Total written", tbw_txt, None),
        ("7d delta", w7_txt, None),
        ("Daily burn rate", rate_txt, Some(Status::Frost)),
        (
            "Wear / Spare",
            format!("{wear_txt} used / {spare_txt} spare"),
            (d.wear.unwrap_or(0.0) >= 85.0).then_some(Status::Caution),
        ),
        (
            "Temperature / Hours",
            format!("{temp_txt} / {hrs_txt}"),
            None,
        ),
        (
            "Media errors / History",
            format!("{err_n} errors / {hist_days} day(s)"),
            (err_n > 0).then_some(Status::Stop),
        ),
    ]));

    let deltas = daily_deltas(samples);
    if !deltas.is_empty() {
        c.append(&daily_write_chart(&deltas, ink));
    } else {
        c.append(&wrapped(
            "Daily write trend chart will populate after a second SMART sample spans at least one hour.",
            &["k-meta", "dim"],
        ));
    }
    c
}

fn daily_write_chart(deltas: &[(String, u64)], shared_ink: SharedInk) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.set_content_height(76);
    area.set_hexpand(true);
    area.add_css_class("chart");
    let data = deltas.to_vec();
    area.set_draw_func(move |a, cr, w, h| {
        let ink = shared_ink.get().unwrap_or_else(|| Ink::of(a));
        let (w, h) = (w as f64, h as f64);
        let pad_top = 12.0;
        let pad_bot = 16.0;
        let plot_h = (h - pad_top - pad_bot).max(8.0);
        let max_v = data.iter().map(|(_, v)| *v).max().unwrap_or(1).max(1) as f64;
        let n = data.len().max(1) as f64;
        let gap = 4.0;
        let bw = ((w - gap * (n - 1.0)) / n).max(3.0);

        // Baseline track.
        cr.set_source_rgba(ink.track.0, ink.track.1, ink.track.2, 0.9);
        cr.rectangle(0.0, pad_top + plot_h, w, 1.0);
        let _ = cr.fill();

        // Bars.
        for (i, (_day, bytes)) in data.iter().enumerate() {
            let frac = (*bytes as f64 / max_v).clamp(0.0, 1.0);
            let bh = (frac * plot_h).max(if *bytes > 0 { 2.0 } else { 0.0 });
            let x = i as f64 * (bw + gap);
            let y = pad_top + plot_h - bh;
            cr.set_source_rgba(ink.accent.0, ink.accent.1, ink.accent.2, 0.85);
            cr.rectangle(x, y, bw, bh);
            let _ = cr.fill();
        }

        // Peak label top-right and first/last day labels along bottom.
        let peak_txt = format!("peak {}/d", human(max_v as u64));
        let layout = a.create_pango_layout(Some(&peak_txt));
        let (_, log) = layout.pixel_extents();
        cr.set_source_rgba(ink.dim.0, ink.dim.1, ink.dim.2, 1.0);
        cr.move_to((w - log.width() as f64).max(0.0), 0.0);
        pangocairo::functions::show_layout(cr, &layout);

        if let Some((first, _)) = data.first() {
            let l = a.create_pango_layout(Some(first));
            cr.move_to(0.0, pad_top + plot_h + 2.0);
            pangocairo::functions::show_layout(cr, &l);
        }
        if data.len() > 1 {
            if let Some((last, _)) = data.last() {
                let l = a.create_pango_layout(Some(last));
                let (_, log) = l.pixel_extents();
                cr.move_to((w - log.width() as f64).max(0.0), pad_top + plot_h + 2.0);
                pangocairo::functions::show_layout(cr, &l);
            }
        }
    });
    area
}

fn fill_io_rows(list: &gtk::Box, s: &Snapshot, query: &str) {
    bar_anchor::widgets::clear(list);
    let q = query.trim().to_ascii_lowercase();
    let rows: Vec<_> = s
        .io_apps
        .iter()
        .filter(|a| {
            q.is_empty()
                || a.name.to_ascii_lowercase().contains(&q)
                || a.detail.to_ascii_lowercase().contains(&q)
        })
        .collect();
    if rows.is_empty() {
        list.append(&wrapped(
            "No per-app I/O write activity recorded yet.",
            &["dim"],
        ));
        return;
    }
    for a in rows {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("rh-diff-row");
        let name = ellipsized(&a.name, &["bright"], gtk::pango::EllipsizeMode::Middle);
        name.set_hexpand(true);
        name.set_xalign(0.0);
        row.append(&name);
        row.append(&badge(if a.from_cgroup { "cgroup" } else { "proc" }, None));
        let metrics = format!(
            "24h {} · 7d {} · {}/s",
            human(a.written_24h),
            human(a.written_7d),
            human(a.write_bps.max(0.0) as u64),
        );
        let ml = label(&metrics, &["dim", "num", "k-meta"]);
        ml.set_xalign(1.0);
        row.append(&ml);
        list.append(&row);
    }
}

fn pill_button(name: &str, active: bool, sensitive: bool) -> gtk::Button {
    let b = gtk::Button::with_label(name);
    b.add_css_class("fleet-pill");
    b.set_focus_on_click(false);
    b.set_sensitive(sensitive);
    set_css_class(&b, "active", active);
    b
}

fn fmt_delta(d: Option<i64>) -> String {
    match d {
        Some(v) if v > 0 => format!("+{}", human(v as u64)),
        Some(v) if v < 0 => format!("-{}", human(v.unsigned_abs())),
        Some(_) => "0 B".into(),
        None => "-".into(),
    }
}
