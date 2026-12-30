//! Snapshot & Rollback View (Tier 5 Open Mode tab 2).

use crate::draw::{Gauge, GaugeSpec, SharedInk};
use crate::widgets::set_css_class;
use crate::window::{run_cmd, spawn_blocking_msg, WinMsg};
use bar_anchor::kit::{
    badge, badge_row, card, confirm_button, ellipsized, filter_chips, heading, kv, scroll_body,
    segmented, wrapped, Emphasis,
};
use bar_anchor::widgets::{label, Status, Tone};
use gtk::prelude::*;
use rh_core::snapper::{can_prune, SnapDiffItem, SnapEntry, SnapperReport};
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapFilter {
    All,
    Bootable,
    Pinned,
    PrePost,
    Timeline,
}

pub struct SnapshotsView {
    pub root: gtk::Box,
    boot_card_box: gtk::Box,
    config_box: gtk::Box,
    list_box: gtk::Box,
    inspector_box: gtk::Box,
    search_entry: RefCell<Option<gtk::Entry>>,
    selected_config: RefCell<String>,
    filter: RefCell<SnapFilter>,
    query: RefCell<String>,
    selected_num: RefCell<Option<u64>>,
    last_diff: RefCell<Option<(String, Vec<SnapDiffItem>)>>,
    diff_error: RefCell<Option<String>>,
    ink: SharedInk,
    tx: async_channel::Sender<WinMsg>,
}

impl SnapshotsView {
    pub fn new(ink: SharedInk, tx: async_channel::Sender<WinMsg>) -> Rc<SnapshotsView> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
        root.add_css_class("rh-workspace");
        root.set_hexpand(true);
        root.set_vexpand(true);

        let boot_card_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&boot_card_box);

        let split = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        split.set_hexpand(true);
        split.set_vexpand(true);

        // Left pane: config picker, filter chips, search, snapshot list.
        let left = gtk::Box::new(gtk::Orientation::Vertical, 8);
        left.set_hexpand(true);
        left.set_vexpand(true);
        let config_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        left.append(&config_box);

        let list_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let (list_overlay, _list_scroll) = scroll_body(&list_box);
        list_overlay.set_vexpand(true);
        left.append(&list_overlay);
        split.append(&left);

        // Right inspector pane (~400px).
        let inspector_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        inspector_box.add_css_class("rh-inspector");
        inspector_box.set_width_request(400);
        inspector_box.set_vexpand(true);
        split.append(&inspector_box);

        root.append(&split);

        Rc::new(SnapshotsView {
            root,
            boot_card_box,
            config_box,
            list_box,
            inspector_box,
            search_entry: RefCell::new(None),
            selected_config: RefCell::new("root".into()),
            filter: RefCell::new(SnapFilter::All),
            query: RefCell::new(String::new()),
            selected_num: RefCell::new(None),
            last_diff: RefCell::new(None),
            diff_error: RefCell::new(None),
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

    pub fn set_diff(&self, key: String, res: Result<Vec<SnapDiffItem>, String>) {
        match res {
            Ok(items) => {
                *self.last_diff.borrow_mut() = Some((key, items));
                *self.diff_error.borrow_mut() = None;
            }
            Err(e) => {
                *self.last_diff.borrow_mut() = None;
                *self.diff_error.borrow_mut() = Some(e);
            }
        }
    }

    pub fn render(
        self: &Rc<Self>,
        report: Option<&SnapperReport>,
        err: Option<&str>,
        online: bool,
    ) {
        let prev_focus = self
            .search_entry
            .borrow()
            .as_ref()
            .is_some_and(|e| e.has_focus());
        *self.search_entry.borrow_mut() = None;
        bar_anchor::widgets::clear(&self.boot_card_box);
        bar_anchor::widgets::clear(&self.config_box);
        bar_anchor::widgets::clear(&self.list_box);
        bar_anchor::widgets::clear(&self.inspector_box);

        if let Some(err) = err {
            let c = card(Some(Status::Stop), Emphasis::Tint);
            c.append(&heading("SNAPSHOTS UNAVAILABLE", None, Some(Status::Stop)));
            c.append(&wrapped(err, &["stop"]));
            self.boot_card_box.append(&c);
            return;
        }
        let Some(report) = report else {
            let c = card(Some(Status::Idle), Emphasis::Quiet);
            c.append(&heading("LOADING SNAPSHOTS", None, None));
            c.append(&wrapped(
                "Reading Snapper configs and limine-snapper-sync status...",
                &["dim"],
            ));
            self.boot_card_box.append(&c);
            return;
        };

        // Ensure selected config exists in report.
        if !report.configs.is_empty()
            && !report
                .configs
                .iter()
                .any(|c| c == &*self.selected_config.borrow())
        {
            *self.selected_config.borrow_mut() = report.configs[0].clone();
        }
        let cur_cfg = self.selected_config.borrow().clone();

        // Top /boot headroom & Limine card.
        let lim = report.limine.as_ref();
        let pct = lim.and_then(|l| l.boot_usage_pct).unwrap_or(0.0);
        let limit = lim.and_then(|l| l.boot_limit_pct).unwrap_or(85.0);
        let boot_tone = if pct >= limit {
            Status::Stop
        } else if pct >= limit - 10.0 {
            Status::Caution
        } else {
            Status::Go
        };
        let bcard = card(
            Some(boot_tone),
            if boot_tone == Status::Go {
                Emphasis::Quiet
            } else {
                Emphasis::Outline
            },
        );
        let b_badge = badge(
            &if let Some(l) = lim {
                format!(
                    "{pct:.1}% of {}",
                    if l.boot_total_text.is_empty() {
                        "?"
                    } else {
                        &l.boot_total_text
                    }
                )
            } else {
                "no limine-snapper-sync".into()
            },
            Some(boot_tone),
        );
        b_badge.add_css_class("num");
        bcard.append(&heading(
            "BOOT HEADROOM & LIMINE-SNAPPER-SYNC",
            Some(b_badge.upcast_ref()),
            Some(boot_tone),
        ));
        if lim.is_some() {
            let gauge = Gauge::new(self.ink.clone());
            gauge.set(GaugeSpec {
                min: 0.0,
                max: 100.0,
                now: pct,
                warn: Some((limit - 10.0).max(0.0)),
                act: Some(limit),
                fill: true,
                tone: match boot_tone {
                    Status::Stop => "stop",
                    Status::Caution => "caution",
                    _ => "go",
                },
                ..Default::default()
            });
            bcard.append(&gauge.area);
        }
        if let Some(l) = lim {
            let info_row = badge_row([
                badge(
                    &format!(
                        "limine-sync {}",
                        if l.version.is_empty() {
                            "?"
                        } else {
                            &l.version
                        }
                    ),
                    None,
                )
                .upcast(),
                badge(
                    &format!(
                        "entries {}",
                        l.snapshot_entries
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "?".into())
                    ),
                    None,
                )
                .upcast(),
                badge(
                    &format!(
                        "files {}",
                        l.snapshot_files
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "?".into())
                    ),
                    None,
                )
                .upcast(),
                badge(
                    &format!(
                        "unused {}",
                        l.unused_files
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "?".into())
                    ),
                    if l.unused_files.unwrap_or(0) > 0 {
                        Some(Status::Caution)
                    } else {
                        None
                    },
                )
                .upcast(),
                badge(
                    &format!(
                        "missing {}",
                        l.missing_files
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "?".into())
                    ),
                    if l.missing_files.unwrap_or(0) > 0 {
                        Some(Status::Stop)
                    } else {
                        None
                    },
                )
                .upcast(),
                badge(
                    &format!(
                        "corrupted {}",
                        l.corrupted_files
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "?".into())
                    ),
                    if l.corrupted_files.unwrap_or(0) > 0 {
                        Some(Status::Stop)
                    } else {
                        None
                    },
                )
                .upcast(),
            ]);
            bcard.append(&info_row);
        }
        // Baseline snapshot creator.
        let create_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let desc_entry = gtk::Entry::new();
        desc_entry.set_hexpand(true);
        desc_entry.set_placeholder_text(Some("Baseline description (e.g. pre-kernel-upgrade)"));
        let create_btn = gtk::Button::with_label(&format!("Create {cur_cfg} baseline"));
        create_btn.add_css_class("flat-chip");
        create_btn.add_css_class("k-mini");
        create_btn.set_sensitive(online);
        {
            let desc_c = desc_entry.clone();
            let cfg_c = cur_cfg.clone();
            let tx = self.tx.clone();
            create_btn.connect_clicked(move |b| {
                let d = desc_c.text().trim().to_string();
                let desc = if d.is_empty() {
                    "roundhouse baseline".into()
                } else {
                    d
                };
                b.set_sensitive(false);
                let cfg_c = cfg_c.clone();
                let tx = tx.clone();
                let rh = rh_core::paths::rh().to_string_lossy().into_owned();
                spawn_blocking_msg(&tx, move || {
                    let res = run_cmd(&rh, &["snapshots", "create", &cfg_c, &desc], 30);
                    WinMsg::ActionDone {
                        label: "Create snapshot".into(),
                        res,
                        refresh_fleet: false,
                        refresh_snaps: true,
                        refresh_storage: false,
                    }
                });
            });
        }
        create_row.append(&desc_entry);
        create_row.append(&create_btn);
        bcard.append(&create_row);
        self.boot_card_box.append(&bcard);

        // Config selector using segmented control (indices into report.configs).
        if !report.configs.is_empty() {
            let active_idx = report
                .configs
                .iter()
                .position(|c| c == &cur_cfg)
                .unwrap_or(0);
            let seg_items: Vec<(usize, &str)> = report
                .configs
                .iter()
                .enumerate()
                .map(|(i, name)| (i, name.as_str()))
                .collect();
            let this = self.clone();
            let report_clone = report.clone();
            let seg = segmented(&seg_items, active_idx, move |idx| {
                if let Some(name) = report_clone.configs.get(idx) {
                    *this.selected_config.borrow_mut() = name.clone();
                    *this.selected_num.borrow_mut() = None;
                    *this.last_diff.borrow_mut() = None;
                    *this.diff_error.borrow_mut() = None;
                    this.render(Some(&report_clone), None, online);
                }
            });
            seg.set_halign(gtk::Align::Start);
            self.config_box.append(&seg);
        }

        let cfg_entries: Vec<&SnapEntry> = report
            .entries
            .iter()
            .filter(|e| e.config == cur_cfg)
            .collect();
        let n_all = cfg_entries.len() as u32;
        let n_boot = cfg_entries.iter().filter(|e| e.bootable).count() as u32;
        let n_pin = cfg_entries.iter().filter(|e| e.important).count() as u32;
        let n_pp = cfg_entries
            .iter()
            .filter(|e| e.snap_type == "pre" || e.snap_type == "post")
            .count() as u32;
        let n_tl = cfg_entries
            .iter()
            .filter(|e| {
                e.cleanup == "timeline" || e.description.to_ascii_lowercase().contains("timeline")
            })
            .count() as u32;

        let active_filter = *self.filter.borrow();
        let chips_data = [
            (SnapFilter::All, "All", Some(n_all)),
            (SnapFilter::Bootable, "Bootable", Some(n_boot)),
            (SnapFilter::Pinned, "Pinned", Some(n_pin)),
            (SnapFilter::PrePost, "Pre/Post", Some(n_pp)),
            (SnapFilter::Timeline, "Timeline", Some(n_tl)),
        ];
        let this = self.clone();
        let report_clone = report.clone();
        let chips = filter_chips(&chips_data, active_filter, move |f| {
            *this.filter.borrow_mut() = f;
            this.render(Some(&report_clone), None, online);
        });
        self.config_box.append(&chips);

        let search = gtk::Entry::new();
        search.add_css_class("search");
        search.set_placeholder_text(Some("Filter snapshot number, date, description... (/)"));
        search.set_text(&self.query.borrow());
        {
            let this = self.clone();
            let report_clone = report.clone();
            search.connect_changed(move |e| {
                *this.query.borrow_mut() = e.text().to_string();
                this.render_list_and_inspector(&report_clone, online);
            });
        }
        self.config_box.append(&search);
        *self.search_entry.borrow_mut() = Some(search.clone());
        if prev_focus {
            search.grab_focus();
        }

        self.render_list_and_inspector(report, online);
    }

    fn render_list_and_inspector(self: &Rc<Self>, report: &SnapperReport, online: bool) {
        bar_anchor::widgets::clear(&self.list_box);
        bar_anchor::widgets::clear(&self.inspector_box);

        let cur_cfg = self.selected_config.borrow().clone();
        let filter = *self.filter.borrow();
        let q = self.query.borrow().trim().to_ascii_lowercase();

        let mut filtered: Vec<&SnapEntry> = report
            .entries
            .iter()
            .filter(|e| e.config == cur_cfg)
            .filter(|e| match filter {
                SnapFilter::All => true,
                SnapFilter::Bootable => e.bootable,
                SnapFilter::Pinned => e.important,
                SnapFilter::PrePost => e.snap_type == "pre" || e.snap_type == "post",
                SnapFilter::Timeline => {
                    e.cleanup == "timeline"
                        || e.description.to_ascii_lowercase().contains("timeline")
                }
            })
            .filter(|e| {
                q.is_empty()
                    || e.number.to_string().contains(&q)
                    || e.date.to_ascii_lowercase().contains(&q)
                    || e.description.to_ascii_lowercase().contains(&q)
            })
            .collect();
        // Newest first (highest number first, keeping #0 at the top).
        filtered.sort_by(|a, b| match (a.number == 0, b.number == 0) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => b.number.cmp(&a.number),
        });

        if self.selected_num.borrow().is_none() {
            if let Some(first) = filtered.first() {
                *self.selected_num.borrow_mut() = Some(first.number);
            }
        }
        let sel_num = *self.selected_num.borrow();

        if filtered.is_empty() {
            self.list_box
                .append(&wrapped("No snapshots match the current filter.", &["dim"]));
        } else {
            for e in &filtered {
                let btn = gtk::Button::new();
                btn.add_css_class("row");
                btn.add_css_class("rh-snap-row");
                btn.set_focus_on_click(false);
                set_css_class(&btn, "selected", sel_num == Some(e.number));

                let outer = gtk::Box::new(gtk::Orientation::Vertical, 3);
                let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let num_lbl = label(&format!("#{}", e.number), &["bright", "num"]);
                num_lbl.set_width_chars(6);
                num_lbl.set_xalign(0.0);
                top.append(&num_lbl);
                let desc = ellipsized(
                    if e.description.is_empty() {
                        "(no description)"
                    } else {
                        &e.description
                    },
                    &[],
                    gtk::pango::EllipsizeMode::End,
                );
                desc.set_hexpand(true);
                desc.set_xalign(0.0);
                top.append(&desc);
                let date_lbl = label(&e.date, &["k-meta", "dim", "num"]);
                date_lbl.set_xalign(1.0);
                top.append(&date_lbl);
                outer.append(&top);

                let mut tags: Vec<gtk::Widget> = vec![badge(&e.snap_type, None).upcast()];
                if e.active {
                    tags.push(badge("active", Some(Status::Go)).upcast());
                }
                if e.default {
                    tags.push(badge("default", Some(Status::Frost)).upcast());
                }
                if e.bootable {
                    tags.push(badge("bootable", Some(Status::Frost)).upcast());
                }
                if e.important {
                    tags.push(badge("pinned", Some(Status::Caution)).upcast());
                }
                if !e.cleanup.is_empty() {
                    tags.push(badge(&e.cleanup, None).upcast());
                }
                outer.append(&badge_row(tags));
                btn.set_child(Some(&outer));

                let this = self.clone();
                let report_clone = report.clone();
                let num = e.number;
                btn.connect_clicked(move |_| {
                    *this.selected_num.borrow_mut() = Some(num);
                    *this.last_diff.borrow_mut() = None;
                    *this.diff_error.borrow_mut() = None;
                    this.render_list_and_inspector(&report_clone, online);
                });
                self.list_box.append(&btn);
            }
        }

        // Right inspector.
        let selected = sel_num.and_then(|n| {
            report
                .entries
                .iter()
                .find(|e| e.config == cur_cfg && e.number == n)
        });
        let Some(entry) = selected else {
            let empty_card = card(None, Emphasis::Quiet);
            empty_card.append(&heading("INSPECTOR", None, None));
            empty_card.append(&wrapped(
                "Select a snapshot to inspect, diff, pin, or prune.",
                &["dim"],
            ));
            self.inspector_box.append(&empty_card);
            return;
        };

        let icard = card(
            if entry.important {
                Some(Status::Caution)
            } else if entry.bootable {
                Some(Status::Frost)
            } else {
                None
            },
            if entry.important || entry.bootable {
                Emphasis::Outline
            } else {
                Emphasis::Quiet
            },
        );
        icard.append(&heading(
            &format!("{} #{}", entry.config.to_uppercase(), entry.number),
            None,
            None,
        ));
        icard.append(&kv(&[
            ("Type", entry.snap_type.clone(), None),
            (
                "Date",
                if entry.date.is_empty() {
                    "live".into()
                } else {
                    entry.date.clone()
                },
                None,
            ),
            (
                "Cleanup",
                if entry.cleanup.is_empty() {
                    "none".into()
                } else {
                    entry.cleanup.clone()
                },
                None,
            ),
            (
                "Pre-number",
                entry
                    .pre_number
                    .map(|n| format!("#{n}"))
                    .unwrap_or_else(|| "-".into()),
                None,
            ),
            (
                "Bootable",
                if entry.bootable {
                    "yes".into()
                } else {
                    "no".into()
                },
                entry.bootable.then_some(Status::Frost),
            ),
            (
                "Pinned",
                if entry.important {
                    "yes".into()
                } else {
                    "no".into()
                },
                entry.important.then_some(Status::Caution),
            ),
        ]));
        if !entry.description.is_empty() {
            icard.append(&wrapped(&entry.description, &["k-meta", "dim"]));
        }

        // Actions: Pin/Unpin, Diff vs pre/prev/live, Prune.
        let actions = bar_anchor::kit::WrapBox::new(6, 6);
        actions.add_css_class("actions");
        let rh = rh_core::paths::rh().to_string_lossy().into_owned();
        if entry.number != 0 {
            let pin_btn = gtk::Button::with_label(if entry.important { "Unpin" } else { "Pin" });
            pin_btn.set_sensitive(online);
            let sub = if entry.important { "unpin" } else { "pin" };
            let cfg_c = entry.config.clone();
            let num_s = entry.number.to_string();
            let rh_c = rh.clone();
            let tx = self.tx.clone();
            pin_btn.connect_clicked(move |b| {
                b.set_sensitive(false);
                let cfg_c = cfg_c.clone();
                let num_s = num_s.clone();
                let rh_c = rh_c.clone();
                let tx = tx.clone();
                spawn_blocking_msg(&tx, move || {
                    let res = run_cmd(&rh_c, &["snapshots", sub, &cfg_c, &num_s], 20);
                    WinMsg::ActionDone {
                        label: if sub == "pin" {
                            "Pin snapshot"
                        } else {
                            "Unpin snapshot"
                        }
                        .into(),
                        res,
                        refresh_fleet: false,
                        refresh_snaps: true,
                        refresh_storage: false,
                    }
                });
            });
            actions.append(&pin_btn);
        }

        let prev_num = entry.pre_number.or_else(|| {
            let mut nums: Vec<u64> = report
                .entries
                .iter()
                .filter(|e| e.config == entry.config && e.number < entry.number && e.number > 0)
                .map(|e| e.number)
                .collect();
            nums.sort_unstable();
            nums.pop()
        });
        if let Some(from) = prev_num {
            let lbl = if entry.pre_number.is_some() {
                format!("Diff vs pre (#{from})")
            } else {
                format!("Diff vs prev (#{from})")
            };
            let diff_btn = gtk::Button::with_label(&lbl);
            diff_btn.set_sensitive(online);
            let cfg_c = entry.config.clone();
            let to = entry.number;
            let rh_c = rh.clone();
            let tx = self.tx.clone();
            diff_btn.connect_clicked(move |_| {
                let key = format!("{cfg_c} #{from}..#{to}");
                let cfg_c = cfg_c.clone();
                let rh_c = rh_c.clone();
                let tx = tx.clone();
                spawn_blocking_msg(&tx, move || {
                    let res = run_cmd(
                        &rh_c,
                        &[
                            "snapshots",
                            "diff",
                            &cfg_c,
                            &from.to_string(),
                            &to.to_string(),
                            "--json",
                        ],
                        30,
                    )
                    .and_then(|raw| {
                        serde_json::from_str::<Vec<SnapDiffItem>>(&raw)
                            .map_err(|e| format!("bad diff JSON: {e}"))
                    });
                    WinMsg::SnapshotDiff { key, res }
                });
            });
            actions.append(&diff_btn);
        }

        if entry.number != 0 {
            let live_btn = gtk::Button::with_label("Diff vs live (#0)");
            live_btn.set_sensitive(online);
            let cfg_c = entry.config.clone();
            let from = entry.number;
            let rh_c = rh.clone();
            let tx = self.tx.clone();
            live_btn.connect_clicked(move |_| {
                let key = format!("{cfg_c} #{from}..#0");
                let cfg_c = cfg_c.clone();
                let rh_c = rh_c.clone();
                let tx = tx.clone();
                spawn_blocking_msg(&tx, move || {
                    let res = run_cmd(
                        &rh_c,
                        &[
                            "snapshots",
                            "diff",
                            &cfg_c,
                            &from.to_string(),
                            "0",
                            "--json",
                        ],
                        30,
                    )
                    .and_then(|raw| {
                        serde_json::from_str::<Vec<SnapDiffItem>>(&raw)
                            .map_err(|e| format!("bad diff JSON: {e}"))
                    });
                    WinMsg::SnapshotDiff { key, res }
                });
            });
            actions.append(&live_btn);
        }

        let prune_guard = can_prune(entry);
        let cfg_c = entry.config.clone();
        let num_s = entry.number.to_string();
        let rh_c = rh.clone();
        let tx = self.tx.clone();
        let prune_btn = confirm_button("Prune", "Confirm prune", move || {
            let cfg_c = cfg_c.clone();
            let num_s = num_s.clone();
            let rh_c = rh_c.clone();
            let tx = tx.clone();
            spawn_blocking_msg(&tx, move || {
                let res = run_cmd(&rh_c, &["snapshots", "prune", &cfg_c, &num_s], 30);
                let ok_msg = res.as_ref().ok().cloned();
                let _ = ok_msg;
                WinMsg::ActionDone {
                    label: "Prune snapshot".into(),
                    res,
                    refresh_fleet: false,
                    refresh_snaps: true,
                    refresh_storage: false,
                }
            });
        });
        if let Err(reason) = prune_guard {
            prune_btn.set_sensitive(false);
            prune_btn.set_tooltip_text(Some(reason));
        } else {
            prune_btn.set_sensitive(online);
        }
        actions.append(&prune_btn);
        icard.append(&actions);
        self.inspector_box.append(&icard);

        // Recessed .well diff viewer.
        let diff_card = card(None, Emphasis::Quiet);
        diff_card.set_vexpand(true);
        let diff_head = match self.last_diff.borrow().as_ref() {
            Some((k, items)) => format!("DIFF · {k} ({})", items.len()),
            None => "DIFF".into(),
        };
        diff_card.append(&heading(&diff_head, None, None));
        let well = gtk::ScrolledWindow::new();
        well.add_css_class("well");
        well.add_css_class("rh-diff-well");
        well.set_vexpand(true);
        well.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        let well_inner = gtk::Box::new(gtk::Orientation::Vertical, 2);
        well_inner.set_margin_top(6);
        well_inner.set_margin_bottom(6);
        well_inner.set_margin_start(8);
        well_inner.set_margin_end(8);
        if let Some(err) = self.diff_error.borrow().as_ref() {
            well_inner.append(&wrapped(err, &["stop"]));
        } else if let Some((_k, items)) = self.last_diff.borrow().as_ref() {
            if items.is_empty() {
                well_inner.append(&wrapped("No file differences.", &["dim"]));
            } else {
                for it in items.iter().take(400) {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    let cls = if it.code.starts_with('+') {
                        "go"
                    } else if it.code.starts_with('-') {
                        "stop"
                    } else {
                        "caution"
                    };
                    let code_lbl = label(&it.code, &[cls, "k-literal", "num"]);
                    code_lbl.set_xalign(0.0);
                    let path_lbl = label(&it.path, &["k-literal"]);
                    path_lbl.set_xalign(0.0);
                    path_lbl.set_selectable(true);
                    row.append(&code_lbl);
                    row.append(&path_lbl);
                    well_inner.append(&row);
                }
                if items.len() > 400 {
                    well_inner.append(&wrapped(
                        &format!("... {} more entries truncated in view", items.len() - 400),
                        &["dim"],
                    ));
                }
            }
        } else {
            well_inner.append(&wrapped(
                "Click Diff vs pre/prev or Diff vs live (#0) to compare files.",
                &["dim"],
            ));
        }
        well.set_child(Some(&well_inner));
        diff_card.append(&well);
        self.inspector_box.append(&diff_card);

        let _ = Tone::Info;
    }
}
