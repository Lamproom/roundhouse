//! Fleet Maintenance Board (Tier 5 Open Mode tab 1).

use crate::widgets::{set_css_class, status};
use crate::window::{run_cmd, spawn_blocking_msg, spawn_detached, WinMsg};
use bar_anchor::kit::{
    badge, badge_row, card, confirm_button, ellipsized, filter_chips, heading, kv, mark_row_detail,
    scroll_body, wrapped, Emphasis, Mark,
};
use bar_anchor::widgets::{label, Status, Tone};
use gtk::prelude::*;
use rh_core::model::{Level, RemoteHost, Snapshot, UpdateGroup};
use rh_core::preflight::{CheckStatus, MaintenancePreflight};
use rh_core::protocol::Request;
use rh_core::{duration, human};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffFilter {
    All,
    Boot,
    Firmware,
    Changed,
    Rebuild,
    Orphans,
    Merges,
    News,
}

pub struct FleetView {
    pub root: gtk::Box,
    sidebar_list: gtk::Box,
    detail_box: gtk::Box,
    search_entry: RefCell<Option<gtk::Entry>>,
    filter: RefCell<DiffFilter>,
    query: RefCell<String>,
    tx: async_channel::Sender<WinMsg>,
}

impl FleetView {
    pub fn new(tx: async_channel::Sender<WinMsg>) -> Rc<FleetView> {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        root.set_hexpand(true);
        root.set_vexpand(true);

        // Left host sidebar (.k-rail).
        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 8);
        sidebar.add_css_class("k-rail");
        sidebar.add_css_class("rh-sidebar");
        sidebar.set_width_request(264);
        sidebar.set_vexpand(true);

        let sb_head = label("FLEET HOSTS", &["k-label", "k-micro"]);
        sb_head.set_xalign(0.0);
        sb_head.set_margin_start(4);
        sidebar.append(&sb_head);

        let sidebar_list = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let (sb_overlay, _sb_scroll) = scroll_body(&sidebar_list);
        sb_overlay.set_vexpand(true);
        sidebar.append(&sb_overlay);
        root.append(&sidebar);

        // Right scrollable workspace.
        let detail_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
        detail_box.add_css_class("rh-workspace");
        detail_box.set_hexpand(true);
        let (detail_overlay, _detail_scroll) = scroll_body(&detail_box);
        detail_overlay.set_hexpand(true);
        detail_overlay.set_vexpand(true);
        root.append(&detail_overlay);

        Rc::new(FleetView {
            root,
            sidebar_list,
            detail_box,
            search_entry: RefCell::new(None),
            filter: RefCell::new(DiffFilter::All),
            query: RefCell::new(String::new()),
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
        remote_err: Option<&str>,
        preflight: Option<&MaintenancePreflight>,
        preflight_err: Option<&str>,
        online: bool,
    ) {
        self.render_sidebar(local, remotes, focused_host);
        self.render_detail(
            local,
            remotes,
            focused_host,
            remote_snap,
            remote_err,
            preflight,
            preflight_err,
            online,
        );
    }

    fn render_sidebar(
        &self,
        local: Option<&Snapshot>,
        remotes: &[RemoteHost],
        focused_host: Option<&str>,
    ) {
        bar_anchor::widgets::clear(&self.sidebar_list);

        // Local host row.
        let local_name = local
            .map(|s| s.host.name.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("local");
        let local_level = local.map(|s| status(s.lamp.level)).unwrap_or(Status::Idle);
        let local_sub = match local {
            Some(s) => {
                let mut parts = Vec::new();
                if s.updates.reboot.is_some() {
                    parts.push("reboot due".into());
                } else if !s.updates.pending.is_empty() {
                    parts.push(format!("{} updates", s.updates.pending.len()));
                } else if !s.lamp.reasons.is_empty() {
                    parts.push(format!("{} alert(s)", s.lamp.reasons.len()));
                } else {
                    parts.push("calm".into());
                }
                parts.push("local".into());
                parts.join(" - ")
            }
            None => "connecting...".into(),
        };
        let row = host_row(
            local_name,
            &local_sub,
            local_level,
            focused_host.is_none(),
            local.map(|s| s.lamp.reasons.len()).unwrap_or(0),
            true,
        );
        let tx = self.tx.clone();
        row.connect_clicked(move |_| {
            let _ = tx.send_blocking(WinMsg::SelectHost(None));
        });
        self.sidebar_list.append(&row);

        for r in remotes {
            let st = if !r.online {
                Status::Idle
            } else {
                status(r.level)
            };
            let reasons = r.reasons.len();
            let sub = if !r.online {
                if r.sleeps {
                    "sleeping".into()
                } else if r.auth_failed {
                    "auth failed".into()
                } else {
                    "offline".into()
                }
            } else if r.stale {
                "stale".into()
            } else if reasons > 0 {
                format!("{reasons} alert(s)")
            } else if r.inspectable {
                "online - inspectable".into()
            } else {
                "online".into()
            };
            let selected = focused_host == Some(r.name.as_str());
            let row = host_row(
                &r.name,
                &sub,
                st,
                selected,
                reasons,
                r.inspectable || !r.online,
            );
            let tx = self.tx.clone();
            let name = r.name.clone();
            row.connect_clicked(move |_| {
                let _ = tx.send_blocking(WinMsg::SelectHost(Some(name.clone())));
            });
            self.sidebar_list.append(&row);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_detail(
        self: &Rc<Self>,
        local: Option<&Snapshot>,
        remotes: &[RemoteHost],
        focused_host: Option<&str>,
        remote_snap: Option<&Snapshot>,
        remote_err: Option<&str>,
        preflight: Option<&MaintenancePreflight>,
        preflight_err: Option<&str>,
        online: bool,
    ) {
        let prev_focus = self
            .search_entry
            .borrow()
            .as_ref()
            .is_some_and(|e| e.has_focus());
        let saved_query = self.query.borrow().clone();
        *self.search_entry.borrow_mut() = None;
        bar_anchor::widgets::clear(&self.detail_box);

        let is_local = focused_host.is_none();
        let snap = if is_local { local } else { remote_snap };

        if !is_local && snap.is_none() {
            let name = focused_host.unwrap_or("peer");
            let meta = remotes.iter().find(|r| r.name == name);
            let c = card(Some(Status::Idle), Emphasis::Quiet);
            c.append(&heading(&name.to_uppercase(), None, None));
            let msg = if let Some(err) = remote_err {
                format!("Could not fetch live snapshot: {err}")
            } else if meta.is_some_and(|r| !r.online && r.sleeps) {
                "Host is sleeping.".into()
            } else if meta.is_some_and(|r| !r.online) {
                "Host is offline.".into()
            } else if meta.is_some_and(|r| !r.inspectable) {
                "Host reports lamp status only (no Switchyard inspection stream).".into()
            } else {
                "Loading remote snapshot...".into()
            };
            c.append(&wrapped(&msg, &["dim"]));
            if let Some(m) = meta {
                for reason in &m.reasons {
                    let mk = match reason.level {
                        Level::Act => Mark::Fail,
                        Level::HeadsUp => Mark::Warn,
                        Level::Calm => Mark::Ok,
                    };
                    c.append(&mark_row_detail(
                        mk,
                        &reason.text,
                        reason.level.as_str(),
                        Some(status(reason.level)),
                        None,
                    ));
                }
            }
            self.detail_box.append(&c);
            return;
        }

        let Some(s) = snap else {
            let c = card(Some(Status::Idle), Emphasis::Quiet);
            c.append(&heading("CONNECTING", None, None));
            c.append(&wrapped(
                "Waiting for Roundhouse daemon snapshot...",
                &["dim"],
            ));
            self.detail_box.append(&c);
            return;
        };

        // 1. Host header & active lamp reasons.
        let tone = status(s.lamp.level);
        let em = if s.lamp.level == Level::Calm {
            Emphasis::Quiet
        } else {
            Emphasis::Tint
        };
        let hdr = card(Some(tone), em);
        let mut badges: Vec<gtk::Widget> = vec![badge(
            if is_local { "LOCAL" } else { "REMOTE PEER" },
            if is_local { Some(Status::Frost) } else { None },
        )
        .upcast()];
        if s.updates.reboot.is_some() {
            badges.push(badge("REBOOT DUE", Some(Status::Caution)).upcast());
        }
        if !s.updates.pending.is_empty() {
            badges.push(
                badge(
                    &format!("{} updates", s.updates.pending.len()),
                    Some(Status::Frost),
                )
                .upcast(),
            );
        }
        if !s.updates.orphans.is_empty() {
            badges.push(
                badge(
                    &format!("{} orphans", s.updates.orphans.len()),
                    Some(Status::Caution),
                )
                .upcast(),
            );
        }
        let chip_row = badge_row(badges);
        hdr.append(&heading(
            &format!(
                "{}  ({} · up {})",
                s.host.name.to_uppercase(),
                s.host.os,
                duration(s.host.uptime)
            ),
            Some(chip_row.upcast_ref()),
            Some(tone),
        ));
        let kernel_line = format!(
            "Kernel {} · {}",
            s.host.kernel,
            s.updates.sentence(s.job(), s.now)
        );
        hdr.append(&wrapped(&kernel_line, &["k-meta", "dim"]));

        if !s.lamp.reasons.is_empty() || !s.lamp.acked.is_empty() {
            for r in &s.lamp.reasons {
                let mk = match r.level {
                    Level::Act => Mark::Fail,
                    Level::HeadsUp => Mark::Warn,
                    Level::Calm => Mark::Ok,
                };
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let inner =
                    mark_row_detail(mk, &r.text, r.level.as_str(), Some(status(r.level)), None);
                inner.set_hexpand(true);
                row.append(&inner);
                if is_local {
                    let ack = gtk::Button::with_label("Ack");
                    ack.add_css_class("flat-chip");
                    ack.add_css_class("k-mini");
                    ack.set_sensitive(online);
                    ack.set_valign(gtk::Align::Center);
                    let key = r.key.clone();
                    let tx = self.tx.clone();
                    ack.connect_clicked(move |_| {
                        let tx = tx.clone();
                        let key = key.clone();
                        spawn_blocking_msg(&tx, move || {
                            let res = rh_core::protocol::request(&Request::Ack {
                                key: key.clone(),
                                secs: None,
                            })
                            .map_err(|e| e.to_string())
                            .and_then(|r| {
                                if r.ok {
                                    Ok(format!("Acknowledged {key}"))
                                } else {
                                    Err(r.error.unwrap_or_else(|| "ack failed".into()))
                                }
                            });
                            WinMsg::ActionDone {
                                label: "Ack".into(),
                                res,
                                refresh_fleet: true,
                                refresh_snaps: false,
                                refresh_storage: false,
                            }
                        });
                    });
                    row.append(&ack);
                }
                hdr.append(&row);
            }
            for r in &s.lamp.acked {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let inner = mark_row_detail(
                    Mark::Note,
                    &format!("{} (acked)", r.text),
                    "acked",
                    None,
                    None,
                );
                inner.set_hexpand(true);
                row.append(&inner);
                if is_local {
                    let undo = gtk::Button::with_label("Undo");
                    undo.add_css_class("flat-chip");
                    undo.add_css_class("k-mini");
                    undo.set_sensitive(online);
                    undo.set_valign(gtk::Align::Center);
                    let key = r.key.clone();
                    let tx = self.tx.clone();
                    undo.connect_clicked(move |_| {
                        let tx = tx.clone();
                        let key = key.clone();
                        spawn_blocking_msg(&tx, move || {
                            let res =
                                rh_core::protocol::request(&Request::Unack { key: key.clone() })
                                    .map_err(|e| e.to_string())
                                    .and_then(|r| {
                                        if r.ok {
                                            Ok(format!("Restored {key}"))
                                        } else {
                                            Err(r.error.unwrap_or_else(|| "unack failed".into()))
                                        }
                                    });
                            WinMsg::ActionDone {
                                label: "Undo ack".into(),
                                res,
                                refresh_fleet: true,
                                refresh_snaps: false,
                                refresh_storage: false,
                            }
                        });
                    });
                    row.append(&undo);
                }
                hdr.append(&row);
            }
        }
        self.detail_box.append(&hdr);

        if is_local {
            // 2. Preflight Readiness card.
            let pre_tone = match preflight {
                Some(p) if !p.ready => Some(Status::Stop),
                Some(p) if p.warnings > 0 => Some(Status::Caution),
                Some(_) => Some(Status::Go),
                None => Some(Status::Idle),
            };
            let pre_em = match preflight {
                Some(p) if !p.ready => Emphasis::Tint,
                Some(p) if p.warnings > 0 => Emphasis::Outline,
                _ => Emphasis::Quiet,
            };
            let pre_card = card(pre_tone, pre_em);
            let pre_badge_txt = match preflight {
                Some(p) if p.ready && p.warnings == 0 => "READY".to_string(),
                Some(p) if p.ready => format!("{} warn", p.warnings),
                Some(p) => format!("{} blocked", p.blockers),
                None => "checking...".to_string(),
            };
            let pre_badge = badge(&pre_badge_txt, pre_tone);
            pre_card.append(&heading(
                "PREFLIGHT READINESS",
                Some(pre_badge.upcast_ref()),
                pre_tone,
            ));
            if let Some(p) = preflight {
                for chk in &p.checks {
                    let (mk, st) = match chk.status {
                        CheckStatus::Pass => (Mark::Ok, Status::Go),
                        CheckStatus::Warn => (Mark::Warn, Status::Caution),
                        CheckStatus::Block => (Mark::Fail, Status::Stop),
                        CheckStatus::Unknown => (Mark::Note, Status::Idle),
                    };
                    pre_card.append(&mark_row_detail(
                        mk,
                        &chk.label,
                        match chk.status {
                            CheckStatus::Pass => "pass",
                            CheckStatus::Warn => "warn",
                            CheckStatus::Block => "block",
                            CheckStatus::Unknown => "info",
                        },
                        Some(st),
                        Some(&chk.detail),
                    ));
                }
            } else if let Some(err) = preflight_err {
                pre_card.append(&wrapped(&format!("Preflight error: {err}"), &["stop"]));
            } else {
                pre_card.append(&wrapped("Running preflight checks...", &["dim"]));
            }
            self.detail_box.append(&pre_card);

            // 3. Safe Upgrade Orchestration card.
            let has_blockers = preflight.is_some_and(|p| p.blockers > 0);
            let run_live = s.updates.run.as_ref().filter(|r| r.state.live());
            let act_card = card(
                if run_live.is_some() {
                    Some(Status::Caution)
                } else {
                    None
                },
                if run_live.is_some() {
                    Emphasis::Outline
                } else {
                    Emphasis::Quiet
                },
            );
            act_card.append(&heading("SAFE UPGRADE ORCHESTRATION", None, None));
            if let Some(run) = run_live {
                act_card.append(&wrapped(&run.text(s.now), &["k-body"]));
            } else if let Some(run) = &s.updates.run {
                act_card.append(&wrapped(
                    &format!("Last run: {}", run.text(s.now)),
                    &["k-meta", "dim"],
                ));
            }
            let actions = bar_anchor::kit::WrapBox::new(8, 6);
            actions.add_css_class("actions");
            let rh = rh_core::paths::rh().to_string_lossy().into_owned();
            if run_live.is_some() {
                let term_btn = gtk::Button::with_label("Go to terminal");
                term_btn.add_css_class("primary");
                term_btn.set_sensitive(online);
                let tx = self.tx.clone();
                term_btn.connect_clicked(move |_| {
                    let _ = tx.send_blocking(WinMsg::Flash(
                        "Check your terminal window running rh updates run.".into(),
                        Tone::Info,
                    ));
                });
                actions.append(&term_btn);
            } else if has_blockers {
                let rh_c = rh.clone();
                let tx = self.tx.clone();
                let upd = confirm_button("Update anyway", "Confirm override", move || {
                    let res = spawn_detached(&rh_c, &["updates".into(), "start".into()]);
                    let msg = match res {
                        Ok(()) => ("Launched update terminal.".into(), Tone::Info),
                        Err(e) => (format!("Failed to launch update: {e}"), Tone::Error),
                    };
                    let _ = tx.send_blocking(WinMsg::Flash(msg.0, msg.1));
                });
                upd.set_sensitive(online);
                actions.append(&upd);
            } else {
                let upd = gtk::Button::with_label("Update now");
                upd.add_css_class("primary");
                upd.set_sensitive(online);
                let rh_c = rh.clone();
                let tx = self.tx.clone();
                upd.connect_clicked(move |_| {
                    let res = spawn_detached(&rh_c, &["updates".into(), "start".into()]);
                    let msg = match res {
                        Ok(()) => ("Launched update terminal.".into(), Tone::Info),
                        Err(e) => (format!("Failed to launch update: {e}"), Tone::Error),
                    };
                    let _ = tx.send_blocking(WinMsg::Flash(msg.0, msg.1));
                });
                actions.append(&upd);
            }
            if run_live.is_none() {
                let after = gtk::Button::with_label("After Switchyard build");
                after.set_sensitive(online);
                let rh_c = rh.clone();
                let tx = self.tx.clone();
                after.connect_clicked(move |_| {
                    let res = spawn_detached(
                        &rh_c,
                        &["updates".into(), "start".into(), "--after-job".into()],
                    );
                    let msg = match res {
                        Ok(()) => ("Queued update after Switchyard build.".into(), Tone::Info),
                        Err(e) => (format!("Failed to queue update: {e}"), Tone::Error),
                    };
                    let _ = tx.send_blocking(WinMsg::Flash(msg.0, msg.1));
                });
                actions.append(&after);
            }
            let chk_btn = gtk::Button::with_label("Check updates");
            chk_btn.set_sensitive(online);
            {
                let rh_c = rh.clone();
                let tx = self.tx.clone();
                chk_btn.connect_clicked(move |b| {
                    b.set_sensitive(false);
                    let rh_c = rh_c.clone();
                    let tx = tx.clone();
                    spawn_blocking_msg(&tx, move || {
                        let res = run_cmd(&rh_c, &["updates", "check"], 180).map(|out| {
                            out.lines()
                                .next()
                                .unwrap_or("Update check complete.")
                                .to_string()
                        });
                        WinMsg::ActionDone {
                            label: "Check updates".into(),
                            res,
                            refresh_fleet: true,
                            refresh_snaps: false,
                            refresh_storage: true,
                        }
                    });
                });
            }
            actions.append(&chk_btn);

            let reload_btn = gtk::Button::with_label("Reload upgraded apps");
            reload_btn.set_sensitive(online);
            {
                let tx = self.tx.clone();
                reload_btn.connect_clicked(move |b| {
                    b.set_sensitive(false);
                    let tx = tx.clone();
                    spawn_blocking_msg(&tx, move || {
                        let res = run_cmd(
                            "lamproom",
                            &["session", "reload", "--upgraded", "--json"],
                            60,
                        )
                        .map(|raw| summarize_reload(&raw));
                        WinMsg::ActionDone {
                            label: "Reload upgraded apps".into(),
                            res,
                            refresh_fleet: true,
                            refresh_snaps: false,
                            refresh_storage: false,
                        }
                    });
                });
            }
            actions.append(&reload_btn);

            if !s.updates.orphans.is_empty() {
                let orphan_btn = gtk::Button::with_label(&format!(
                    "Clean orphans ({})",
                    s.updates.orphans.len()
                ));
                orphan_btn.set_sensitive(online);
                let rh_c = rh.clone();
                let tx = self.tx.clone();
                orphan_btn.connect_clicked(move |_| {
                    let res = spawn_detached(
                        &rh_c,
                        &["clean".into(), "orphans".into(), "--window".into()],
                    );
                    let msg = match res {
                        Ok(()) => ("Opened orphan cleanup terminal.".into(), Tone::Info),
                        Err(e) => (format!("Failed to launch cleanup: {e}"), Tone::Error),
                    };
                    let _ = tx.send_blocking(WinMsg::Flash(msg.0, msg.1));
                });
                actions.append(&orphan_btn);
            }
            act_card.append(&actions);
            self.detail_box.append(&act_card);
        }

        // 4. Categorized package diffs (Arch) or storage/SMART peer summary (non-Arch).
        if s.updates.supported {
            self.render_arch_diffs(s, &saved_query, prev_focus);
        } else {
            self.render_peer_health(s);
        }
    }

    fn render_arch_diffs(self: &Rc<Self>, s: &Snapshot, saved_query: &str, restore_focus: bool) {
        let u = &s.updates;
        let diff_card = card(None, Emphasis::Quiet);
        diff_card.append(&heading("PENDING UPDATES & DIFFS", None, None));

        let n_boot = u
            .pending
            .iter()
            .filter(|p| p.group == UpdateGroup::Boot)
            .count() as u32;
        let n_fw = u.firmware.len() as u32;
        let n_changed = u
            .pending
            .iter()
            .filter(|p| p.group == UpdateGroup::Changed)
            .count() as u32;
        let n_rebuild = u
            .pending
            .iter()
            .filter(|p| p.group == UpdateGroup::Rebuild)
            .count() as u32;
        let n_orphans = u.orphans.len() as u32;
        let n_merges = u.merge.len() as u32;
        let n_news = u.news.len() as u32;
        let n_all = n_boot + n_fw + n_changed + n_rebuild;

        let active = *self.filter.borrow();
        let chips_data = [
            (DiffFilter::All, "All", Some(n_all)),
            (DiffFilter::Boot, "Boot/Kernel", Some(n_boot)),
            (DiffFilter::Firmware, "Firmware", Some(n_fw)),
            (DiffFilter::Changed, "Changed", Some(n_changed)),
            (DiffFilter::Rebuild, "Rebuilds", Some(n_rebuild)),
            (DiffFilter::Orphans, "Orphans", Some(n_orphans)),
            (DiffFilter::Merges, "Merges", Some(n_merges)),
            (DiffFilter::News, "News", Some(n_news)),
        ];
        let this = self.clone();
        let list_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let list_for_chips = list_box.clone();
        let snap_clone = s.clone();
        let chips = filter_chips(&chips_data, active, move |f| {
            *this.filter.borrow_mut() = f;
            fill_diff_rows(&list_for_chips, &snap_clone, f, &this.query.borrow());
        });
        diff_card.append(&chips);

        let search = gtk::Entry::new();
        search.add_css_class("search");
        search.set_placeholder_text(Some("Filter packages, firmware, news... (/)"));
        search.set_text(saved_query);
        {
            let this = self.clone();
            let list_for_search = list_box.clone();
            let snap_clone = s.clone();
            search.connect_changed(move |e| {
                let q = e.text().to_string();
                *this.query.borrow_mut() = q.clone();
                fill_diff_rows(&list_for_search, &snap_clone, *this.filter.borrow(), &q);
            });
        }
        diff_card.append(&search);
        *self.search_entry.borrow_mut() = Some(search.clone());
        if restore_focus {
            search.grab_focus();
        }

        fill_diff_rows(&list_box, s, active, saved_query);
        diff_card.append(&list_box);
        self.detail_box.append(&diff_card);
    }

    fn render_peer_health(&self, s: &Snapshot) {
        let disks_card = card(None, Emphasis::Quiet);
        disks_card.append(&heading("DISKS & FILESYSTEMS", None, None));
        if s.disks.is_empty() {
            disks_card.append(&wrapped("No filesystems reported.", &["dim"]));
        } else {
            let mut rows = Vec::new();
            for d in &s.disks {
                for fs in &d.filesystems {
                    let pct = if fs.total > 0 {
                        fs.used as f32 / fs.total as f32 * 100.0
                    } else {
                        0.0
                    };
                    let ro = fs.readonly || fs.turned_readonly;
                    let st = if ro || fs.stale || pct >= 92.0 {
                        Some(Status::Stop)
                    } else if pct >= 80.0 {
                        Some(Status::Caution)
                    } else {
                        Some(Status::Go)
                    };
                    let mount = fs.mounts.first().map(String::as_str).unwrap_or(&d.name);
                    let val = if ro {
                        format!("{pct:.0}% (read-only)")
                    } else if fs.stale {
                        "stale".into()
                    } else {
                        format!("{pct:.0}% ({} free)", human(fs.avail))
                    };
                    rows.push((mount.to_string(), val, st));
                }
            }
            if rows.is_empty() {
                disks_card.append(&wrapped("No mounted filesystems reported.", &["dim"]));
            } else {
                disks_card.append(&kv(&rows));
            }
        }
        self.detail_box.append(&disks_card);

        if !s.machine.health.arrays.is_empty() {
            let arr_card = card(None, Emphasis::Quiet);
            arr_card.append(&heading("STORAGE ARRAYS", None, None));
            for a in &s.machine.health.arrays {
                let st = status(a.level);
                let mk = match a.level {
                    Level::Act => Mark::Fail,
                    Level::HeadsUp => Mark::Warn,
                    Level::Calm => Mark::Ok,
                };
                arr_card.append(&mark_row_detail(
                    mk,
                    &a.text,
                    a.level.as_str(),
                    Some(st),
                    None,
                ));
            }
            self.detail_box.append(&arr_card);
        }

        if !s.machine.health.smart.is_empty() {
            let smart_card = card(None, Emphasis::Quiet);
            smart_card.append(&heading("SMART SUMMARY", None, None));
            for h in &s.machine.health.smart {
                let bad = h.failing || h.dead;
                let mk = if bad { Mark::Fail } else { Mark::Ok };
                let st = if bad { Status::Stop } else { Status::Go };
                smart_card.append(&mark_row_detail(
                    mk,
                    &format!("{} ({})", h.name, h.model.as_deref().unwrap_or("unknown")),
                    h.bytes_written
                        .map(human)
                        .unwrap_or_else(|| "?".into())
                        .as_str(),
                    Some(st),
                    Some(&h.sentence()),
                ));
            }
            self.detail_box.append(&smart_card);
        }
    }
}

fn host_row(
    name: &str,
    sub: &str,
    st: Status,
    selected: bool,
    reasons: usize,
    sensitive: bool,
) -> gtk::Button {
    let btn = gtk::Button::new();
    btn.add_css_class("row");
    btn.add_css_class("rh-host-row");
    btn.set_focus_on_click(false);
    set_css_class(&btn, "selected", selected);
    btn.set_sensitive(sensitive);

    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 9);
    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("fleet-dot");
    dot.add_css_class(match st {
        Status::Go => "go",
        Status::Caution | Status::Burn => "caution",
        Status::Stop => "stop",
        _ => "idle",
    });
    dot.set_valign(gtk::Align::Center);
    outer.append(&dot);

    let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
    text.set_hexpand(true);
    let title = ellipsized(name, &["bright"], gtk::pango::EllipsizeMode::End);
    title.set_xalign(0.0);
    let sub_lbl = ellipsized(sub, &["k-meta", "dim"], gtk::pango::EllipsizeMode::End);
    sub_lbl.set_xalign(0.0);
    text.append(&title);
    text.append(&sub_lbl);
    outer.append(&text);

    if reasons > 0 {
        let count = badge(&reasons.to_string(), Some(st));
        count.add_css_class("num");
        outer.append(&count);
    }

    btn.set_child(Some(&outer));
    btn
}

fn fill_diff_rows(box_w: &gtk::Box, s: &Snapshot, filter: DiffFilter, query: &str) {
    bar_anchor::widgets::clear(box_w);
    let q = query.trim().to_ascii_lowercase();
    let matches = |text: &str| q.is_empty() || text.to_ascii_lowercase().contains(&q);
    let u = &s.updates;
    let mut count = 0usize;

    let add_pkg = |p: &rh_core::model::Update| {
        if !matches(&p.name) && !matches(&p.old) && !matches(&p.new) {
            return;
        }
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("rh-diff-row");
        let name = ellipsized(&p.name, &["bright"], gtk::pango::EllipsizeMode::Middle);
        name.set_hexpand(true);
        name.set_xalign(0.0);
        row.append(&name);
        let note = p.note();
        if !note.is_empty() {
            row.append(&badge(
                &note,
                if p.big { Some(Status::Caution) } else { None },
            ));
        }
        if p.reboot {
            row.append(&badge("reboot", Some(Status::Caution)));
        }
        let change = label(&p.change(), &["dim", "num"]);
        change.set_xalign(1.0);
        row.append(&change);
        box_w.append(&row);
    };

    match filter {
        DiffFilter::All | DiffFilter::Boot => {
            for p in u.pending.iter().filter(|p| p.group == UpdateGroup::Boot) {
                if matches(&p.name) || matches(&p.old) || matches(&p.new) {
                    add_pkg(p);
                    count += 1;
                }
            }
            if filter == DiffFilter::All {
                for p in u.pending.iter().filter(|p| p.group == UpdateGroup::Changed) {
                    if matches(&p.name) || matches(&p.old) || matches(&p.new) {
                        add_pkg(p);
                        count += 1;
                    }
                }
                for p in u.pending.iter().filter(|p| p.group == UpdateGroup::Rebuild) {
                    if matches(&p.name) || matches(&p.old) || matches(&p.new) {
                        add_pkg(p);
                        count += 1;
                    }
                }
                for f in &u.firmware {
                    if matches(&f.device) || matches(&f.summary) {
                        let row = mark_row_detail(
                            Mark::Warn,
                            &format!("Firmware: {}", f.device),
                            &format!("{} -> {}", f.old, f.new),
                            Some(Status::Frost),
                            (!f.summary.is_empty()).then_some(f.summary.as_str()),
                        );
                        box_w.append(&row);
                        count += 1;
                    }
                }
            }
        }
        DiffFilter::Changed => {
            for p in u.pending.iter().filter(|p| p.group == UpdateGroup::Changed) {
                if matches(&p.name) || matches(&p.old) || matches(&p.new) {
                    add_pkg(p);
                    count += 1;
                }
            }
        }
        DiffFilter::Rebuild => {
            for p in u.pending.iter().filter(|p| p.group == UpdateGroup::Rebuild) {
                if matches(&p.name) || matches(&p.old) || matches(&p.new) {
                    add_pkg(p);
                    count += 1;
                }
            }
        }
        DiffFilter::Firmware => {
            for f in &u.firmware {
                if matches(&f.device) || matches(&f.summary) {
                    let row = mark_row_detail(
                        Mark::Warn,
                        &f.device,
                        &format!("{} -> {}", f.old, f.new),
                        Some(Status::Frost),
                        (!f.summary.is_empty()).then_some(f.summary.as_str()),
                    );
                    box_w.append(&row);
                    count += 1;
                }
            }
        }
        DiffFilter::Orphans => {
            for o in &u.orphans {
                if matches(o) {
                    box_w.append(&mark_row_detail(
                        Mark::Warn,
                        o,
                        "orphan",
                        Some(Status::Caution),
                        None,
                    ));
                    count += 1;
                }
            }
        }
        DiffFilter::Merges => {
            for m in &u.merge {
                if matches(m) {
                    box_w.append(&mark_row_detail(
                        Mark::Note,
                        m,
                        "pacnew",
                        Some(Status::Caution),
                        None,
                    ));
                    count += 1;
                }
            }
        }
        DiffFilter::News => {
            for n in &u.news {
                if matches(&n.title) {
                    box_w.append(&mark_row_detail(
                        Mark::Note,
                        &n.title,
                        &rh_core::clock(n.at),
                        None,
                        Some(&n.link),
                    ));
                    count += 1;
                }
            }
        }
    }

    if count == 0 {
        box_w.append(&wrapped("Nothing matching this filter.", &["dim"]));
    }
}

fn summarize_reload(raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return "Reloaded upgraded Lamproom binaries.".into();
    };
    let restarted = v
        .get("restarted")
        .and_then(serde_json::Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let deferred = v
        .get("deferred")
        .and_then(serde_json::Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    format!("Reload complete: {restarted} restarted, {deferred} deferred.")
}
