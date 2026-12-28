//! Roundhouse's own building blocks: each core's load, vital signs that a
//! click charts, folds that keep detail one click down, and a row list that
//! reuses its widgets between snapshots. Labels and the panel's header,
//! tabs, notice and footer are `bar_anchor::widgets`; gauges and charts are
//! `draw`.

use crate::draw::{hatch, Gauge, GaugeSpec, Rgb, SharedInk};
use bar_anchor::widgets::{label, Status};
use gtk::prelude::*;
use rh_core::model::Level;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Toggles a CSS class only when its state changes, avoiding spurious GTK
/// restyling on 1 s updates.
pub(crate) fn set_css_class(w: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if w.has_css_class(class) != on {
        if on {
            w.add_css_class(class);
        } else {
            w.remove_css_class(class);
        }
    }
}

/// The shared look's state for a lamp level: its class colors a lamp, a
/// chip, a meter or a line of text.
pub fn status(level: Level) -> Status {
    match level {
        Level::Calm => Status::Go,
        Level::HeadsUp => Status::Caution,
        Level::Act => Status::Stop,
    }
}

/// The span a sparkline shows, in seconds: the last minute.
pub const WINDOW: f64 = 60.0;

/// Where each value sits across a sparkline, 0 (oldest) to 1 (now), placed by
/// when it was sampled. `times` and `values` end at the same sample. Values
/// older than the window are dropped, except the one just before it, so the
/// line runs in from the left edge.
pub fn place(values: &[f32], times: &[f64]) -> Vec<(f64, f32)> {
    let n = values.len().min(times.len());
    if n == 0 {
        return vec![];
    }
    let (values, times) = (&values[values.len() - n..], &times[times.len() - n..]);
    let last = times[n - 1];
    let first = times.iter().rposition(|t| last - t >= WINDOW).unwrap_or(0);
    (first..n)
        .map(|i| (1.0 - (last - times[i]) / WINDOW, values[i]))
        .collect()
}

/// Load on each core: a pair of thin bars per physical core, one per
/// thread, in the widget's CSS `color`. Work at normal priority is solid;
/// work at nice (which yields) is hatched. A core the desktop's apps are
/// fenced off is underlined.
#[derive(Clone)]
pub struct Cores {
    pub area: gtk::DrawingArea,
    data: Rc<RefCell<Vec<rh_core::model::Core>>>,
    fenced_mask: RefCell<Vec<usize>>,
    tip_init: Cell<bool>,
}

impl Cores {
    pub fn new() -> Cores {
        let area = gtk::DrawingArea::new();
        area.set_content_height(24);
        area.set_hexpand(true);
        area.add_css_class("cores");
        let data: Rc<RefCell<Vec<rh_core::model::Core>>> = Rc::new(RefCell::new(vec![]));
        let d = data.clone();
        area.set_draw_func(move |a, cr, w, h| {
            let cores = &*d.borrow();
            if cores.is_empty() {
                return;
            }
            let c = a.color();
            let (r, g, b) = (c.red() as f64, c.green() as f64, c.blue() as f64);
            let rgb = Rgb(r, g, b);
            let (w, h) = (w as f64, h as f64);
            let bar_h = h - 3.0;
            let gap = 4.0;
            let n = cores.len() as f64;
            let core_w = ((w - gap * (n - 1.0)) / n).max(1.0);
            // Pass 1: batch all empty tracks.
            cr.set_source_rgba(r, g, b, 0.12);
            for (i, core) in cores.iter().enumerate() {
                let x0 = i as f64 * (core_w + gap);
                let k = core.threads.len().max(1) as f64;
                let tw = ((core_w - (k - 1.0)) / k).max(1.0);
                for j in 0..core.threads.len() {
                    let x = x0 + j as f64 * (tw + 1.0);
                    cr.rectangle(x, 0.0, tw, bar_h);
                }
            }
            let _ = cr.fill();
            // Pass 2: hatched nice bars (uses cached 3x3 pattern).
            for (i, core) in cores.iter().enumerate() {
                let x0 = i as f64 * (core_w + gap);
                let k = core.threads.len().max(1) as f64;
                let tw = ((core_w - (k - 1.0)) / k).max(1.0);
                for (j, t) in core.threads.iter().enumerate() {
                    let busy = (t.busy as f64 / 100.0).clamp(0.0, 1.0) * bar_h;
                    let nice = ((t.nice as f64 / 100.0).clamp(0.0, 1.0) * bar_h).min(busy);
                    if nice > 0.0 {
                        let x = x0 + j as f64 * (tw + 1.0);
                        hatch(cr, x, bar_h - nice, tw, nice, rgb, a.scale_factor());
                    }
                }
            }
            // Pass 3: batch all solid normal bars.
            cr.set_source_rgba(r, g, b, 1.0);
            for (i, core) in cores.iter().enumerate() {
                let x0 = i as f64 * (core_w + gap);
                let k = core.threads.len().max(1) as f64;
                let tw = ((core_w - (k - 1.0)) / k).max(1.0);
                for (j, t) in core.threads.iter().enumerate() {
                    let busy = (t.busy as f64 / 100.0).clamp(0.0, 1.0) * bar_h;
                    let nice = ((t.nice as f64 / 100.0).clamp(0.0, 1.0) * bar_h).min(busy);
                    if busy > nice {
                        let x = x0 + j as f64 * (tw + 1.0);
                        cr.rectangle(x, bar_h - busy, tw, busy - nice);
                    }
                }
            }
            let _ = cr.fill();
            // Pass 4: batch all fenced underlines.
            cr.set_source_rgba(r, g, b, 0.55);
            let mut any_fenced = false;
            for (i, core) in cores.iter().enumerate() {
                if core.fenced {
                    let x0 = i as f64 * (core_w + gap);
                    cr.rectangle(x0, h - 1.5, core_w, 1.5);
                    any_fenced = true;
                }
            }
            if any_fenced {
                let _ = cr.fill();
            }
        });
        Cores {
            area,
            data,
            fenced_mask: RefCell::new(Vec::new()),
            tip_init: Cell::new(false),
        }
    }

    pub fn set(&self, cores: &[rh_core::model::Core]) {
        let q = |v: f32| (v.clamp(0.0, 100.0) / 100.0 * 42.0).round() as u16;
        let same = {
            let cur = self.data.borrow();
            cur.len() == cores.len()
                && cur.iter().zip(cores).all(|(a, b)| {
                    a.fenced == b.fenced
                        && a.threads.len() == b.threads.len()
                        && a.threads
                            .iter()
                            .zip(&b.threads)
                            .all(|(ta, tb)| q(ta.busy) == q(tb.busy) && q(ta.nice) == q(tb.nice))
                })
        };
        if !same {
            *self.data.borrow_mut() = cores.to_vec();
            self.area.queue_draw();
        }
        let fenced_now: Vec<usize> = cores
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.fenced.then_some(i))
            .collect();
        if !self.tip_init.get() || *self.fenced_mask.borrow() != fenced_now {
            self.tip_init.set(true);
            let mut tip = "Each pair is one core, a bar per thread. Hatched: work at nice or idle weight, which yields to everything else.".to_string();
            if !fenced_now.is_empty() {
                use std::fmt::Write as _;
                tip.push_str(" Underlined: core ");
                for (k, i) in fenced_now.iter().enumerate() {
                    if k > 0 {
                        tip.push_str(", ");
                    }
                    let _ = write!(tip, "{i}");
                }
                tip.push_str(" is outside the desktop apps' cpuset, kept for the session.");
            }
            self.area.set_tooltip_text(Some(&tip));
            *self.fenced_mask.borrow_mut() = fenced_now;
        }
    }
}

/// What one row shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RowData {
    pub name: String,
    pub detail: String,
    pub right: String,
    /// Severity class for the right-hand text: "", "go", "caution" or
    /// "stop".
    pub right_class: &'static str,
    /// Meter fill 0..1; `None` hides the meter.
    pub meter: Option<f64>,
    /// "", "go", "caution", "stop", or "yield" (hatched: work that steps
    /// aside).
    pub meter_class: &'static str,
    /// A gauge in place of the plain meter: limits, recent range.
    pub gauge: Option<GaugeSpec>,
    /// A group heading (a disk above its filesystems).
    pub head: bool,
    /// Faded: something that just went away and is about to leave the list.
    pub dim: bool,
    /// What hovering says; empty for nothing.
    pub tip: String,
}

pub struct Row {
    root: gtk::Box,
    name: gtk::Label,
    detail: gtk::Label,
    right: gtk::Label,
    gauge: RefCell<Option<Gauge>>,
    ink: SharedInk,
    last: RefCell<Option<RowData>>,
}

impl Row {
    fn new(ink: SharedInk) -> Row {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 3);
        root.add_css_class("row");
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name = label("", &[]);
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let detail = label("", &["detail"]);
        detail.set_hexpand(true);
        detail.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let right = label("", &["right", "num"]);
        right.set_xalign(1.0);
        top.append(&name);
        top.append(&detail);
        top.append(&right);
        root.append(&top);
        Row {
            root,
            name,
            detail,
            right,
            gauge: RefCell::new(None),
            ink,
            last: RefCell::new(None),
        }
    }

    fn set(&self, d: RowData) {
        let mut last = self.last.borrow_mut();
        if last.as_ref() == Some(&d) {
            return;
        }
        let prev = last.as_ref();
        if prev.is_none_or(|p| p.name != d.name) {
            self.name.set_label(&d.name);
        }
        if prev.is_none_or(|p| p.detail != d.detail) {
            self.detail.set_label(&d.detail);
        }
        if prev.is_none_or(|p| p.right != d.right) {
            self.right.set_label(&d.right);
        }
        if prev.is_none_or(|p| p.tip != d.tip) {
            self.root
                .set_tooltip_text(Some(d.tip.as_str()).filter(|t| !t.is_empty()));
        }
        if prev.is_none_or(|p| p.right_class != d.right_class) {
            for c in ["go", "caution", "stop"] {
                set_css_class(&self.right, c, d.right_class == c);
            }
        }
        if prev.is_none_or(|p| p.head != d.head) {
            set_css_class(&self.root, "head", d.head);
        }
        if prev.is_none_or(|p| p.dim != d.dim) {
            set_css_class(&self.root, "dim", d.dim);
        }
        let spec = d
            .gauge
            .clone()
            .or_else(|| d.meter.map(|f| GaugeSpec::share(f, d.meter_class)));
        match spec {
            Some(spec) => {
                let mut slot = self.gauge.borrow_mut();
                let g = slot.get_or_insert_with(|| {
                    let g = Gauge::new(self.ink.clone());
                    self.root.append(&g.area);
                    g
                });
                if !g.area.is_visible() {
                    g.area.set_visible(true);
                }
                g.set(spec);
            }
            None => {
                if let Some(g) = self.gauge.borrow().as_ref() {
                    if g.area.is_visible() {
                        g.area.set_visible(false);
                    }
                }
            }
        }
        *last = Some(d);
    }
}

/// A vertical list of rows that grows and shrinks to fit, reusing widgets so
/// a refresh never flickers.
pub struct Rows {
    pub root: gtk::Box,
    rows: RefCell<Vec<Row>>,
    ink: SharedInk,
}

impl Rows {
    pub fn new(ink: SharedInk) -> Rows {
        Rows {
            root: gtk::Box::new(gtk::Orientation::Vertical, 0),
            rows: RefCell::new(vec![]),
            ink,
        }
    }

    pub fn set(&self, items: Vec<RowData>) {
        let mut rows = self.rows.borrow_mut();
        while rows.len() < items.len() {
            let r = Row::new(self.ink.clone());
            self.root.append(&r.root);
            rows.push(r);
        }
        while rows.len() > items.len() {
            if let Some(r) = rows.pop() {
                self.root.remove(&r.root);
            }
        }
        for (r, d) in rows.iter().zip(items) {
            r.set(d);
        }
    }

    pub fn redact_detail(&self, name: &str, text: &str) {
        for r in self.rows.borrow().iter() {
            if r.name.label() == name {
                r.detail.set_label(text);
                if let Some(last) = r.last.borrow_mut().as_mut() {
                    last.detail = text.to_string();
                }
            }
        }
    }
}

/// A section kept one click down: a line with its title and a summary,
/// and its body under it while open. It stays as you left it.
pub struct Fold {
    pub root: gtk::Box,
    pub summary: gtk::Label,
    pub body: gtk::Box,
    pub aside: gtk::Label,
    pub revealer: gtk::Revealer,
}

impl Fold {
    pub fn new(title: &str) -> Fold {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("fold");
        let head = gtk::Button::new();
        head.add_css_class("fold-head");
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let t = label(title, &[]);
        let summary = label("", &["detail", "num"]);
        summary.set_hexpand(true);
        summary.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let aside = label("", &["right", "num"]);
        let chevron = label("\u{203a}", &["chevron"]);
        line.append(&t);
        line.append(&summary);
        line.append(&aside);
        line.append(&chevron);
        head.set_child(Some(&line));
        let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
        body.add_css_class("fold-body");
        let revealer = gtk::Revealer::new();
        revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        revealer.set_transition_duration(180);
        revealer.set_child(Some(&body));
        root.append(&head);
        root.append(&revealer);
        {
            let (root, revealer) = (root.clone(), revealer.clone());
            head.connect_clicked(move |_| {
                let open = !revealer.reveals_child();
                revealer.set_reveal_child(open);
                set_css_class(&root, "open", open);
            });
        }
        Fold {
            root,
            summary,
            body,
            aside,
            revealer,
        }
    }

    pub fn is_open(&self) -> bool {
        self.revealer.reveals_child()
    }

    pub fn set(&self, summary: &str, aside: &str) {
        if self.summary.label() != summary {
            self.summary.set_label(summary);
        }
        if self.aside.label() != aside {
            self.aside.set_label(aside);
        }
    }
}

/// One vital sign: its name and reading on a line, its gauge under them.
/// A click charts it.
pub struct Vital {
    pub root: gtk::Box,
    pub name: gtk::Label,
    pub right: gtk::Label,
    pub gauge: Gauge,
    last_name: RefCell<String>,
    last_right: RefCell<String>,
    last_tone: RefCell<String>,
}

impl Vital {
    pub fn new(name: &str, ink: SharedInk) -> Vital {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 2);
        root.add_css_class("vital");
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name_lbl = label(name, &["v-name"]);
        name_lbl.set_hexpand(true);
        name_lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let right = label("", &["v-read", "num"]);
        right.set_xalign(1.0);
        top.append(&name_lbl);
        top.append(&right);
        let gauge = Gauge::new(ink);
        root.append(&top);
        root.append(&gauge.area);
        Vital {
            root,
            name: name_lbl,
            right,
            gauge,
            last_name: RefCell::new(name.to_string()),
            last_right: RefCell::new(String::new()),
            last_tone: RefCell::new(String::new()),
        }
    }

    /// The reading, colored by what the lamp says about it ("" for none).
    pub fn set(&self, name: &str, right: &str, tone: &str, spec: GaugeSpec) {
        if self.last_name.borrow().as_str() != name {
            self.name.set_label(name);
            let mut ln = self.last_name.borrow_mut();
            ln.clear();
            ln.push_str(name);
        }
        if self.last_right.borrow().as_str() != right {
            self.right.set_label(right);
            let mut lr = self.last_right.borrow_mut();
            lr.clear();
            lr.push_str(right);
        }
        if self.last_tone.borrow().as_str() != tone {
            for s in Status::ALL {
                let cls = s.class();
                set_css_class(&self.right, cls, tone == cls);
            }
            let mut lt = self.last_tone.borrow_mut();
            lt.clear();
            lt.push_str(tone);
        }
        self.gauge.set(spec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparklines_follow_time_not_index() {
        // Five-second samples while closed, then one-second samples once the
        // drawer opens.
        let times = [0.0, 5.0, 10.0, 60.0, 65.0, 66.0, 67.0];
        let values = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
        let p = place(&values, &times);
        // The window is the last minute; 5.0 is just before it and stays so
        // the line enters from the left edge.
        assert_eq!(p.first(), Some(&(1.0 - 62.0 / 60.0, 2.0)));
        assert_eq!(p.last(), Some(&(1.0, 7.0)));
        // 65 s and 66 s are one second apart, not one slot.
        let (a, b) = (p[p.len() - 3].0, p[p.len() - 2].0);
        assert!((b - a - 1.0 / 60.0).abs() < 1e-9);
    }

    #[test]
    fn series_align_at_their_end() {
        // CPU skips the first sample, so it is one shorter than the times.
        let p = place(&[10.0, 20.0], &[0.0, 1.0, 2.0]);
        assert_eq!(p, vec![(1.0 - 1.0 / 60.0, 10.0), (1.0, 20.0)]);
    }
}
