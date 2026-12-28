//! Readings drawn so they read at a glance: a gauge that places a value
//! between its floor and its limit with its recent low and high, the one
//! chart, a bar split into parts, and the apps' traffic both ways.
//!
//! Colors are the shared look's `@ba_` tokens, looked up on the widget so a
//! user stylesheet that redefines one recolors these too.

use gtk::cairo::Context;
use gtk::prelude::*;
use gtk::{cairo, pango};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Cached palette shared across widgets and refreshed once per `Board::render`.
pub type SharedInk = Rc<Cell<Option<Ink>>>;

#[inline]
fn resolve_ink(shared: &SharedInk, w: &impl IsA<gtk::Widget>) -> Ink {
    shared.get().unwrap_or_else(|| Ink::of(w))
}

#[inline]
fn quant(v: f64) -> i32 {
    (v.clamp(0.0, 1.0) * 2048.0).round() as i32
}

#[inline]
fn quant_opt(g: &GaugeSpec, v: Option<f32>) -> Option<i32> {
    v.map(|x| quant(g.at(x)))
}

fn gauge_vis_eq(a: &GaugeSpec, b: &GaugeSpec) -> bool {
    let a_ok = a.max > a.min;
    let b_ok = b.max > b.min;
    if a_ok != b_ok {
        return false;
    }
    if !a_ok {
        return true;
    }
    let a_norm = a.at(a.now);
    let b_norm = b.at(b.now);
    a.fill == b.fill
        && a.tone == b.tone
        && (a_norm > 0.0) == (b_norm > 0.0)
        && quant(a_norm) == quant(b_norm)
        && quant_opt(a, a.warn) == quant_opt(b, b.warn)
        && quant_opt(a, a.act) == quant_opt(b, b.act)
        && a.range.map(|(l, h)| (quant(a.at(l)), quant(a.at(h))))
            == b.range.map(|(l, h)| (quant(b.at(l)), quant(b.at(h))))
}

fn rgb_key(c: Rgb) -> (u8, u8, u8) {
    let q = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    (q(c.0), q(c.1), q(c.2))
}

type HatchEntry = ((u8, u8, u8), i32, cairo::SurfacePattern);

thread_local! {
    static HATCH_CACHE: RefCell<Vec<HatchEntry>> = const { RefCell::new(Vec::new()) };
}

fn hatch_pattern(c: Rgb, scale: i32) -> Option<cairo::SurfacePattern> {
    let scale = scale.max(1);
    let key = rgb_key(c);
    HATCH_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((_, _, pat)) = cache.iter().find(|(k, s, _)| *k == key && *s == scale) {
            return Some(pat.clone());
        }
        // Rasterize anti-aliased diagonal lines at device scale to preserve the
        // original ~47% ink coverage and crisp HiDPI edges.
        let tile = 3.0;
        let px = (tile * scale as f64).round() as i32;
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, px, px).ok()?;
        surf.set_device_scale(scale as f64, scale as f64);
        let cr = Context::new(&surf).ok()?;
        paint(&cr, c, 0.3);
        let _ = cr.paint();
        paint(&cr, c, 0.95);
        cr.set_line_width(1.0);
        for off in [-2.0 * tile, -tile, 0.0, tile, 2.0 * tile] {
            cr.move_to(off - 1.0, tile + 1.0);
            cr.line_to(off + tile + 1.0, -1.0);
        }
        let _ = cr.stroke();
        drop(cr);
        let pat = cairo::SurfacePattern::create(&surf);
        pat.set_extend(cairo::Extend::Repeat);
        pat.set_filter(cairo::Filter::Bilinear);
        if cache.len() >= 8 {
            cache.remove(0);
        }
        cache.push((key, scale, pat.clone()));
        Some(pat)
    })
}

/// A color, 0..1 per channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgb(pub f64, pub f64, pub f64);

impl Rgb {
    pub fn hex(self) -> String {
        let c = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        format!("#{:02x}{:02x}{:02x}", c(self.0), c(self.1), c(self.2))
    }

    fn mix(self, o: Rgb, t: f64) -> Rgb {
        Rgb(
            self.0 + (o.0 - self.0) * t,
            self.1 + (o.1 - self.1) * t,
            self.2 + (o.2 - self.2) * t,
        )
    }
}

/// The palette, as the widget's stylesheet has it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ink {
    pub accent: Rgb,
    pub go: Rgb,
    pub caution: Rgb,
    pub stop: Rgb,
    pub violet: Rgb,
    pub track: Rgb,
    pub tile: Rgb,
    pub dim: Rgb,
    pub bright: Rgb,
    pub idle: Rgb,
}

impl Ink {
    pub fn of(w: &impl IsA<gtk::Widget>) -> Ink {
        let ba = bar_anchor::look::Ink::of(w);
        let c = |t: (f64, f64, f64)| Rgb(t.0, t.1, t.2);
        Ink {
            accent: c(ba.accent),
            go: c(ba.go),
            caution: c(ba.caution),
            stop: c(ba.stop),
            violet: c(ba.violet),
            track: c(ba.track),
            tile: c(ba.tile),
            dim: c(ba.dim),
            bright: c(ba.bright),
            idle: c(ba.idle),
        }
    }

    /// The color a tone class names: "go", "caution", "stop", else accent.
    pub fn tone(&self, class: &str) -> Rgb {
        match class {
            "go" => self.go,
            "caution" => self.caution,
            "stop" => self.stop,
            _ => self.accent,
        }
    }

    /// Colors for the parts of a split bar, in order: two hues, then each
    /// lighter, then grey for the rest.
    pub fn series(&self, i: usize) -> Rgb {
        match i {
            0 => self.accent,
            1 => self.violet,
            2 => self.accent.mix(self.bright, 0.5),
            3 => self.violet.mix(self.bright, 0.5),
            _ => self.idle,
        }
    }
}

fn paint(cr: &Context, c: Rgb, a: f64) {
    cr.set_source_rgba(c.0, c.1, c.2, a);
}

fn rounded(cr: &Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let pi = std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -pi / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, pi / 2.0);
    cr.arc(x + r, y + h - r, r, pi / 2.0, pi);
    cr.arc(x + r, y + r, r, pi, 1.5 * pi);
    cr.close_path();
}

/// Diagonal lines across a rectangle: work that yields to you.
pub(crate) fn hatch(cr: &Context, x: f64, y: f64, w: f64, h: f64, c: Rgb, scale: i32) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    if let Some(pat) = hatch_pattern(c, scale) {
        let _ = cr.save();
        let _ = cr.set_source(&pat);
        cr.rectangle(x, y, w, h);
        let _ = cr.fill();
        let _ = cr.restore();
        return;
    }
    cr.save().ok();
    cr.rectangle(x, y, w, h);
    cr.clip();
    paint(cr, c, 0.3);
    cr.paint().ok();
    paint(cr, c, 0.95);
    cr.set_line_width(1.0);
    let mut s = x - h;
    while s < x + w {
        cr.move_to(s, y + h);
        cr.line_to(s + h, y);
        s += 3.0;
    }
    let _ = cr.stroke();
    cr.restore().ok();
}

/// Text drawn at a point using a reused `pango::Layout`. `align` is 0 (start
/// at x), 0.5 (centered) or 1 (end at x). Returns the text's width.
fn text_with_layout(
    layout: &pango::Layout,
    cr: &Context,
    s: &str,
    x: f64,
    y: f64,
    align: f64,
    c: Rgb,
) -> f64 {
    layout.set_text(s);
    let (w, _) = layout.pixel_size();
    let w = w as f64;
    cr.move_to(x - w * align, y);
    paint(cr, c, 1.0);
    pangocairo::functions::show_layout(cr, layout);
    w
}

/// The low and high of a series over the window a sparkline shows.
pub fn window_range(values: &[f32], times: &[f64]) -> Option<(f32, f32)> {
    let n = values.len().min(times.len());
    if n < 2 {
        return None;
    }
    let v_off = values.len() - n;
    let t_off = times.len() - n;
    let last = times[t_off + n - 1];
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    let mut count = 0usize;
    for i in (0..n).rev() {
        if last - times[t_off + i] > crate::widgets::WINDOW {
            break;
        }
        let v = values[v_off + i];
        lo = lo.min(v);
        hi = hi.max(v);
        count += 1;
    }
    (count >= 2).then_some((lo, hi))
}

/// The low and high of `max(a[i], b[i])` aligned at the end over the sparkline
/// window, without allocating an intermediate `Vec`.
pub fn window_range_max2(a: &[f32], b: &[f32], times: &[f64]) -> Option<(f32, f32)> {
    let n = a.len().min(b.len()).min(times.len());
    if n < 2 {
        return None;
    }
    let a_off = a.len() - n;
    let b_off = b.len() - n;
    let t_off = times.len() - n;
    let last = times[t_off + n - 1];
    let mut lo = f32::INFINITY;
    let mut hi = f32::NEG_INFINITY;
    let mut count = 0usize;
    for i in (0..n).rev() {
        if last - times[t_off + i] > crate::widgets::WINDOW {
            break;
        }
        let v = a[a_off + i].max(b[b_off + i]);
        lo = lo.min(v);
        hi = hi.max(v);
        count += 1;
    }
    (count >= 2).then_some((lo, hi))
}

/// What a gauge shows. The track runs `min` to `max`; from `warn` it is
/// tinted where the lamp turns yellow, from `act` where it turns red. A
/// marker gauge draws `range` (the recent low and high) as a band and `now`
/// as a bar across it; a fill gauge fills up to `now`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GaugeSpec {
    pub min: f32,
    pub max: f32,
    pub now: f32,
    pub warn: Option<f32>,
    pub act: Option<f32>,
    pub range: Option<(f32, f32)>,
    pub fill: bool,
    /// "", "go", "caution", "stop" or "yield" (hatched).
    pub tone: &'static str,
}

impl GaugeSpec {
    /// A fill from 0 to `frac` of 1.
    pub fn share(frac: f64, tone: &'static str) -> GaugeSpec {
        GaugeSpec {
            min: 0.0,
            max: 1.0,
            now: frac as f32,
            fill: true,
            tone,
            ..Default::default()
        }
    }

    /// Where `v` sits along the track, 0 to 1.
    pub fn at(&self, v: f32) -> f64 {
        let span = (self.max - self.min).max(f32::EPSILON);
        ((v - self.min) / span).clamp(0.0, 1.0) as f64
    }
}

/// A gauge: one small bar that says where a reading is, where it has been
/// and where trouble starts.
#[derive(Clone)]
pub struct Gauge {
    pub area: gtk::DrawingArea,
    spec: Rc<RefCell<GaugeSpec>>,
}

impl Gauge {
    pub fn new(ink: SharedInk) -> Gauge {
        let area = gtk::DrawingArea::new();
        area.set_content_height(14);
        area.set_hexpand(true);
        area.add_css_class("gauge");
        let spec = Rc::new(RefCell::new(GaugeSpec::default()));
        let s = spec.clone();
        area.set_draw_func(move |a, cr, w, h| {
            let g = s.borrow();
            if g.max <= g.min {
                return;
            }
            let ink = resolve_ink(&ink, a);
            let (w, h) = (w as f64, h as f64);
            let mid = h / 2.0;
            let x = |v: f32| g.at(v) * w;
            // The track, then where the lamp would turn yellow and red.
            let (ty, th) = (mid - 2.0, 4.0);
            rounded(cr, 0.0, ty, w, th, 2.0);
            paint(cr, ink.track, 1.0);
            let _ = cr.fill();
            if let Some(warn) = g.warn {
                let end = g.act.unwrap_or(g.max);
                if end > warn {
                    cr.rectangle(x(warn), ty, x(end) - x(warn), th);
                    paint(cr, ink.caution, 0.55);
                    let _ = cr.fill();
                }
            }
            if let Some(act) = g.act.filter(|a| *a < g.max) {
                cr.rectangle(x(act), ty, w - x(act), th);
                paint(cr, ink.stop, 0.65);
                let _ = cr.fill();
            }
            if g.fill {
                let fw = x(g.now);
                if fw > 0.0 {
                    if g.tone == "yield" {
                        hatch(cr, 0.0, ty, fw.max(2.0), th, ink.accent, a.scale_factor());
                    } else {
                        rounded(cr, 0.0, ty, fw.max(2.0), th, 2.0);
                        paint(cr, ink.tone(g.tone), 1.0);
                        let _ = cr.fill();
                    }
                }
                return;
            }
            // The recent low and high, then now.
            if let Some((lo, hi)) = g.range {
                let (x0, x1) = (x(lo.min(g.now)), x(hi.max(g.now)));
                rounded(cr, x0 - 1.0, mid - 5.0, (x1 - x0) + 2.0, 10.0, 3.0);
                paint(cr, ink.accent, 0.28);
                let _ = cr.fill();
            }
            let xn = x(g.now).clamp(1.5, w - 1.5);
            rounded(cr, xn - 3.5, 0.0, 7.0, h, 2.0);
            paint(cr, ink.tile, 1.0);
            let _ = cr.fill();
            rounded(cr, xn - 1.5, 1.0, 3.0, h - 2.0, 1.5);
            paint(cr, ink.tone(g.tone), 1.0);
            let _ = cr.fill();
        });
        Gauge { area, spec }
    }

    pub fn set(&self, spec: GaugeSpec) {
        if !gauge_vis_eq(&self.spec.borrow(), &spec) {
            *self.spec.borrow_mut() = spec;
            self.area.queue_draw();
        }
    }
}

/// Value formatter for chart low/high annotations, kept as a plain enum so
/// `ChartSpec` can implement `PartialEq` without allocating a closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartFmt {
    Percent,
    Celsius,
    Percent1,
    BytesRate,
    BitsRate,
}

impl ChartFmt {
    pub fn format(self, v: f32) -> String {
        match self {
            ChartFmt::Percent => format!("{v:.0}%"),
            ChartFmt::Celsius => format!("{v:.0}°C"),
            ChartFmt::Percent1 => format!("{v:.1}%"),
            ChartFmt::BytesRate => rh_core::collect::net::rate_in(v as f64, "bytes"),
            ChartFmt::BitsRate => rh_core::collect::net::rate_in(v as f64, "bits"),
        }
    }
}

/// What the chart shows: one series on a fixed scale, placed across the
/// chart from 0 (its left edge) to 1 (now), with an optional heads-up line.
/// Over an hour or a day each point is a stretch of time: `points` are
/// their means and `band` their lows and highs.
#[derive(Debug, Clone, PartialEq)]
pub struct ChartSpec {
    pub points: Vec<(f64, f32)>,
    pub band: Vec<(f64, f32, f32)>,
    pub min: f32,
    pub max: f32,
    /// The heads-up line and its words ("heads-up 85°C").
    pub warn: Option<(f32, String)>,
    pub fmt: ChartFmt,
    /// Under the left edge, the middle and the right edge.
    pub axis: [&'static str; 3],
    /// Said in the middle while there is nothing to draw.
    pub empty: &'static str,
}

struct PreparedChart {
    spec: ChartSpec,
    lo: Option<(f64, f32)>,
    hi: Option<(f64, f32)>,
    lo_label: String,
    hi_label: String,
}

impl PreparedChart {
    fn from_spec(spec: ChartSpec) -> Self {
        let (lo, hi) = if spec.band.len() >= 2 {
            let mut lo: Option<(f64, f32)> = None;
            let mut hi: Option<(f64, f32)> = None;
            for &(at, l, h) in &spec.band {
                if at < 0.0 {
                    continue;
                }
                if lo.is_none_or(|q| l < q.1) {
                    lo = Some((at, l));
                }
                if hi.is_none_or(|q| h > q.1) {
                    hi = Some((at, h));
                }
            }
            (lo, hi)
        } else {
            let mut lo: Option<(f64, f32)> = None;
            let mut hi: Option<(f64, f32)> = None;
            for &(at, v) in &spec.points {
                if at < 0.0 {
                    continue;
                }
                if lo.is_none_or(|q| v < q.1) {
                    lo = Some((at, v));
                }
                if hi.is_none_or(|q| v > q.1) {
                    hi = Some((at, v));
                }
            }
            (lo, hi)
        };
        let lo_label = match (lo, hi) {
            (Some(l), Some(h)) if h.1 > l.1 => format!("low {}", spec.fmt.format(l.1)),
            _ => String::new(),
        };
        let hi_label = hi
            .map(|h| format!("high {}", spec.fmt.format(h.1)))
            .unwrap_or_default();
        PreparedChart {
            spec,
            lo,
            hi,
            lo_label,
            hi_label,
        }
    }
}

/// The one chart: big enough to read, with its high and its low labelled,
/// the line that matters drawn in, and time along the bottom.
#[derive(Clone)]
pub struct Chart {
    pub area: gtk::DrawingArea,
    spec: Rc<RefCell<Option<PreparedChart>>>,
}

impl Chart {
    pub fn new(ink: SharedInk) -> Chart {
        let area = gtk::DrawingArea::new();
        area.set_content_height(112);
        area.set_hexpand(true);
        area.add_css_class("chart");
        let spec: Rc<RefCell<Option<PreparedChart>>> = Rc::new(RefCell::new(None));
        let layout_cache: Rc<RefCell<Option<pango::Layout>>> = Rc::new(RefCell::new(None));
        let s = spec.clone();
        area.set_draw_func(move |a, cr, w, h| {
            let spec = s.borrow();
            let Some(p) = spec.as_ref() else {
                return;
            };
            let c = &p.spec;
            let ink = resolve_ink(&ink, a);
            let mut lc = layout_cache.borrow_mut();
            let layout = lc.get_or_insert_with(|| a.create_pango_layout(None));
            let (w, h) = (w as f64, h as f64);
            let (top, bottom) = (16.0, h - 16.0);
            let span = (c.max - c.min).max(f32::EPSILON) as f64;
            let y = |v: f32| bottom - (bottom - top) * ((v - c.min) as f64 / span).clamp(0.0, 1.0);
            let x = |at: f64| at.clamp(0.0, 1.0) * w;
            // Time along the bottom.
            let axis = h - 13.0;
            text_with_layout(layout, cr, c.axis[0], 0.0, axis, 0.0, ink.dim);
            text_with_layout(layout, cr, c.axis[1], w / 2.0, axis, 0.5, ink.dim);
            text_with_layout(layout, cr, c.axis[2], w, axis, 1.0, ink.dim);
            // Where the lamp turns yellow.
            if let Some((warn, words)) = &c.warn {
                let yw = y(*warn);
                cr.rectangle(0.0, top, w, (yw - top).max(0.0));
                paint(cr, ink.caution, 0.08);
                let _ = cr.fill();
                cr.set_dash(&[3.0, 3.0], 0.0);
                cr.set_line_width(1.0);
                cr.move_to(0.0, yw);
                cr.line_to(w, yw);
                paint(cr, ink.caution, 0.9);
                let _ = cr.stroke();
                cr.set_dash(&[], 0.0);
                text_with_layout(
                    layout,
                    cr,
                    words,
                    2.0,
                    (yw - 14.0).max(0.0),
                    0.0,
                    ink.caution,
                );
            }
            let pts = &c.points;
            if pts.len() < 2 {
                text_with_layout(
                    layout,
                    cr,
                    c.empty,
                    w / 2.0,
                    (top + bottom) / 2.0 - 6.0,
                    0.5,
                    ink.dim,
                );
                return;
            }
            if c.band.len() >= 2 {
                // Each stretch's low and high, as one band.
                let (first, rest) = c.band.split_first().expect("two or more");
                cr.move_to(x(first.0), y(first.2));
                for b in rest {
                    cr.line_to(x(b.0), y(b.2));
                }
                for b in c.band.iter().rev() {
                    cr.line_to(x(b.0), y(b.1));
                }
                cr.close_path();
                paint(cr, ink.accent, 0.22);
                let _ = cr.fill();
            } else {
                cr.move_to(x(pts[0].0), bottom);
                for pt in pts {
                    cr.line_to(x(pt.0), y(pt.1));
                }
                cr.line_to(x(pts[pts.len() - 1].0), bottom);
                cr.close_path();
                paint(cr, ink.accent, 0.14);
                let _ = cr.fill();
            }
            for (i, pt) in pts.iter().enumerate() {
                if i == 0 {
                    cr.move_to(x(pt.0), y(pt.1));
                } else {
                    cr.line_to(x(pt.0), y(pt.1));
                }
            }
            paint(cr, ink.accent, 1.0);
            cr.set_line_width(1.6);
            cr.set_line_join(cairo::LineJoin::Round);
            let _ = cr.stroke();
            let align = |px: f64| {
                if px > w * 0.8 {
                    1.0
                } else if px < w * 0.2 {
                    0.0
                } else {
                    0.5
                }
            };
            let pi2 = std::f64::consts::TAU;
            if let (Some(hi), Some(lo)) = (p.hi, p.lo) {
                if !p.lo_label.is_empty() {
                    let (lx, ly) = (x(lo.0), y(lo.1));
                    cr.arc(lx, ly, 2.5, 0.0, pi2);
                    paint(cr, ink.dim, 1.0);
                    let _ = cr.fill();
                    text_with_layout(
                        layout,
                        cr,
                        &p.lo_label,
                        lx,
                        (ly + 4.0).min(bottom - 2.0),
                        align(lx),
                        ink.dim,
                    );
                }
                let (hx, hy) = (x(hi.0), y(hi.1));
                cr.arc(hx, hy, 2.5, 0.0, pi2);
                paint(cr, ink.bright, 1.0);
                let _ = cr.fill();
                text_with_layout(
                    layout,
                    cr,
                    &p.hi_label,
                    hx,
                    (hy - 15.0).max(0.0),
                    align(hx),
                    ink.bright,
                );
            }
        });
        Chart { area, spec }
    }

    pub fn set(&self, spec: ChartSpec) {
        if self.spec.borrow().as_ref().map(|p| &p.spec) != Some(&spec) {
            *self.spec.borrow_mut() = Some(PreparedChart::from_spec(spec));
            self.area.queue_draw();
        }
    }
}

/// One part of a split bar.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    /// Share of the whole bar, 0 to 1.
    pub share: f64,
    /// Index into `Ink::series`.
    pub color: usize,
    /// Hatched: work that yields to you.
    pub hatched: bool,
}

/// A bar split into parts (apps on the CPU, disks in the space you have),
/// the rest of it empty track.
#[derive(Clone)]
pub struct Split {
    pub area: gtk::DrawingArea,
    parts: Rc<RefCell<Vec<Part>>>,
}

impl Split {
    pub fn new(height: i32, ink: SharedInk) -> Split {
        let area = gtk::DrawingArea::new();
        area.set_content_height(height);
        area.set_hexpand(true);
        let parts: Rc<RefCell<Vec<Part>>> = Rc::new(RefCell::new(vec![]));
        let p = parts.clone();
        area.set_draw_func(move |a, cr, w, h| {
            let ink = resolve_ink(&ink, a);
            let (w, h) = (w as f64, h as f64);
            cr.save().ok();
            rounded(cr, 0.0, 0.0, w, h, 4.0);
            cr.clip();
            paint(cr, ink.track, 1.0);
            cr.paint().ok();
            let mut x = 0.0;
            for part in p.borrow().iter() {
                let pw =
                    (part.share.clamp(0.0, 1.0) * w).max(if part.share > 0.0 { 2.0 } else { 0.0 });
                let c = ink.series(part.color);
                if part.hatched {
                    hatch(cr, x, 0.0, pw, h, c, a.scale_factor());
                } else {
                    cr.rectangle(x, 0.0, pw, h);
                    paint(cr, c, 1.0);
                    let _ = cr.fill();
                }
                x += pw;
                // A hairline between parts.
                cr.rectangle(x, 0.0, 1.0, h);
                paint(cr, ink.tile, 1.0);
                let _ = cr.fill();
                x += 1.0;
            }
            cr.restore().ok();
        });
        Split { area, parts }
    }

    pub fn set(&self, parts: Vec<Part>) {
        let same = {
            let cur = self.parts.borrow();
            cur.len() == parts.len()
                && cur.iter().zip(&parts).all(|(a, b)| {
                    a.color == b.color
                        && a.hatched == b.hatched
                        && (a.share > 0.0) == (b.share > 0.0)
                        && quant(a.share) == quant(b.share)
                })
        };
        if !same {
            *self.parts.borrow_mut() = parts;
            self.area.queue_draw();
        }
    }
}

/// The key under a split bar: a colored swatch before each name. `names`
/// pairs each name with its series color, or `None` for empty track.
pub fn key_markup(ink: &Ink, names: &[(String, Option<usize>)]) -> String {
    names
        .iter()
        .map(|(n, c)| {
            let color = c.map_or(ink.track, |i| ink.series(i));
            format!(
                "<span foreground=\"{}\">\u{25a0}</span>\u{a0}{}",
                color.hex(),
                glib_escape(n)
            )
        })
        .collect::<Vec<_>>()
        .join("\u{2003} ")
}

fn glib_escape(s: &str) -> String {
    gtk::glib::markup_escape_text(s).to_string()
}

/// An app's traffic both ways.
#[derive(Debug, Clone, PartialEq)]
pub struct Flow {
    pub name: String,
    pub down: f64,
    pub up: f64,
    pub down_text: String,
    pub up_text: String,
    /// It just closed its last connection: drawn faded.
    pub gone: bool,
}

/// Where a rate sits on the log scale the traffic chart uses: 100 B/s at the
/// center line up to 100 MB/s at the edge.
pub fn log_share(bytes: f64) -> f64 {
    if bytes < 1.0 {
        return 0.0;
    }
    ((bytes.log10() - 2.0) / 6.0).clamp(0.03, 1.0)
}

/// Download to the left of each app's name, upload to the right, on one log
/// scale, so a 5 MB/s upload and a 900 B/s trickle both show.
#[derive(Clone)]
pub struct Traffic {
    pub area: gtk::DrawingArea,
    flows: Rc<RefCell<Vec<Flow>>>,
}

/// Height of one app's line in the traffic chart.
const FLOW_H: f64 = 30.0;

impl Traffic {
    pub fn new(ink: SharedInk) -> Traffic {
        let area = gtk::DrawingArea::new();
        area.set_hexpand(true);
        area.add_css_class("traffic");
        let flows: Rc<RefCell<Vec<Flow>>> = Rc::new(RefCell::new(vec![]));
        let name_layout_cache: Rc<RefCell<Option<pango::Layout>>> = Rc::new(RefCell::new(None));
        let small_layout_cache: Rc<RefCell<Option<pango::Layout>>> = Rc::new(RefCell::new(None));
        let f = flows.clone();
        area.set_draw_func(move |a, cr, w, _| {
            let ink = resolve_ink(&ink, a);
            let mut nlc = name_layout_cache.borrow_mut();
            let name_layout = nlc.get_or_insert_with(|| {
                let l = a.create_pango_layout(None);
                l.set_ellipsize(pango::EllipsizeMode::End);
                l.set_alignment(pango::Alignment::Center);
                l
            });
            let mut slc = small_layout_cache.borrow_mut();
            let small_layout = slc.get_or_insert_with(|| a.create_pango_layout(None));
            let w = w as f64;
            let name_w = (w * 0.34).min(150.0);
            let (left_end, right_start) = ((w - name_w) / 2.0, (w + name_w) / 2.0);
            let bar_w = left_end - 4.0;
            name_layout.set_width((name_w * pango::SCALE as f64) as i32);
            text_with_layout(
                small_layout,
                cr,
                "\u{2193} download",
                left_end - 4.0,
                0.0,
                1.0,
                ink.dim,
            );
            text_with_layout(
                small_layout,
                cr,
                "upload \u{2191}",
                right_start + 4.0,
                0.0,
                0.0,
                ink.dim,
            );
            for (i, fl) in f.borrow().iter().enumerate() {
                let y = 16.0 + i as f64 * FLOW_H;
                let alpha = if fl.gone { 0.35 } else { 1.0 };
                let dw = log_share(fl.down) * bar_w;
                let uw = log_share(fl.up) * bar_w;
                if dw > 0.0 {
                    rounded(cr, left_end - 4.0 - dw, y + 3.0, dw, 9.0, 2.0);
                    paint(cr, ink.accent, alpha);
                    let _ = cr.fill();
                }
                if uw > 0.0 {
                    rounded(cr, right_start + 4.0, y + 3.0, uw, 9.0, 2.0);
                    paint(cr, ink.violet, alpha);
                    let _ = cr.fill();
                }
                name_layout.set_text(&fl.name);
                cr.move_to(left_end, y);
                paint(cr, if fl.gone { ink.dim } else { ink.bright }, 1.0);
                pangocairo::functions::show_layout(cr, name_layout);
                text_with_layout(
                    small_layout,
                    cr,
                    &fl.down_text,
                    left_end - 4.0,
                    y + 14.0,
                    1.0,
                    ink.dim,
                );
                text_with_layout(
                    small_layout,
                    cr,
                    &fl.up_text,
                    right_start + 4.0,
                    y + 14.0,
                    0.0,
                    ink.dim,
                );
            }
        });
        Traffic { area, flows }
    }

    pub fn set(&self, flows: Vec<Flow>) {
        let same = {
            let cur = self.flows.borrow();
            cur.len() == flows.len()
                && cur.iter().zip(&flows).all(|(a, b)| {
                    a.name == b.name
                        && a.down_text == b.down_text
                        && a.up_text == b.up_text
                        && a.gone == b.gone
                        && quant(log_share(a.down)) == quant(log_share(b.down))
                        && quant(log_share(a.up)) == quant(log_share(b.up))
                })
        };
        if !same {
            let h = (16.0 + flows.len() as f64 * FLOW_H) as i32;
            if self.area.content_height() != h {
                self.area.set_content_height(h);
            }
            let vis = !flows.is_empty();
            if self.area.is_visible() != vis {
                self.area.set_visible(vis);
            }
            *self.flows.borrow_mut() = flows;
            self.area.queue_draw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_is_the_low_and_high_inside_the_window() {
        // 0 s falls outside the minute; it starts the line but is not part
        // of the range.
        let times = [0.0, 10.0, 40.0, 70.0];
        let values = [99.0, 61.0, 79.0, 74.0];
        assert_eq!(window_range(&values, &times), Some((61.0, 79.0)));
        assert_eq!(window_range(&[5.0], &[1.0]), None);
    }

    #[test]
    fn gauge_places_values_on_its_track() {
        let g = GaugeSpec {
            min: 30.0,
            max: 95.0,
            now: 74.0,
            ..Default::default()
        };
        assert!((g.at(62.5) - 0.5).abs() < 1e-6);
        assert_eq!(g.at(10.0), 0.0);
        assert_eq!(g.at(120.0), 1.0);
    }

    #[test]
    fn traffic_scale_shows_a_trickle_and_a_flood() {
        assert_eq!(log_share(0.0), 0.0);
        // 900 B/s still draws, 5 MB/s nearly fills, 100 MB/s fills.
        assert!(log_share(900.0) > 0.1);
        assert!(log_share(5e6) > 0.75 && log_share(5e6) < 1.0);
        assert_eq!(log_share(1e8), 1.0);
    }

    #[test]
    fn colors_print_as_hex() {
        assert_eq!(Rgb(1.0, 0.0, 0.5).hex(), "#ff0080");
    }

    #[test]
    fn chart_spec_diff_detects_changes_and_ignores_identical() {
        let base = ChartSpec {
            points: vec![(0.0, 10.0), (1.0, 20.0)],
            band: vec![],
            min: 0.0,
            max: 100.0,
            warn: Some((80.0, "heads-up 80%".into())),
            fmt: ChartFmt::Percent,
            axis: ["1 min ago", "30 s", "now"],
            empty: "Collecting",
        };
        assert_eq!(base, base.clone());
        let mut diff_pts = base.clone();
        diff_pts.points[1].1 = 21.0;
        assert_ne!(base, diff_pts);
        let mut diff_fmt = base.clone();
        diff_fmt.fmt = ChartFmt::BitsRate;
        assert_ne!(base, diff_fmt);
        let mut diff_rate = base.clone();
        diff_rate.fmt = ChartFmt::BytesRate;
        assert_ne!(diff_fmt, diff_rate);
        let mut diff_warn = base.clone();
        diff_warn.warn = Some((85.0, "heads-up 85%".into()));
        assert_ne!(base, diff_warn);
        let mut diff_axis = base.clone();
        diff_axis.axis = ["1 h ago", "30 min", "now"];
        assert_ne!(base, diff_axis);
        let mut diff_empty = base.clone();
        diff_empty.empty = "No history";
        assert_ne!(base, diff_empty);
        assert_eq!(ChartFmt::Percent.format(42.4), "42%");
        assert_eq!(ChartFmt::Celsius.format(71.6), "72°C");
        assert_eq!(ChartFmt::Percent1.format(12.34), "12.3%");
        assert_eq!(ChartFmt::BytesRate.format(84_000.0), "84 kB/s");
        assert_eq!(ChartFmt::BitsRate.format(125_000.0), "1.0 Mb/s");
    }
}
