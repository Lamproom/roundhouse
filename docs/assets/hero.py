#!/usr/bin/env python3
"""Writes docs/assets/hero.svg: the README's animated hero.

A 14 second loop on the suite's desk, the same Tuesday afternoon every
Lamproom hero shows, under the real waybar. A click on Roundhouse's green
lamp springs the drawer out of it, and the camera rises with it: FROSTYARCH,
calm, the sentence that says so, the vital signs on their gauges and the
CPU temperature's last minute charted. A click on Memory charts memory
instead, and a click on 24h reaches back a day. The Network tab shows the
way out hop by hop with the public IP hidden, the links and the apps'
traffic both ways; the Storage tab shows all local space split by disk and
each disk's temperature and filesystems. A click outside closes the drawer
and the camera comes back down to the bar.

The bar, the drawer's look and the desk come from dot-files' herokit
(docs/bar/herokit, beside this checkout; DOT_FILES=<dir> points elsewhere):
the bar is drawn from the real waybar config, the drawer's sizes and colors
from bar-anchor's look.css and palette.rs and from this repo's
crates/rh-board/src/style.css. The drawer below is built widget for widget
the way crates/rh-board/src/drawer.rs, widgets.rs and draw.rs build it, so
the hero and the drawer change together. dot-files' desktop tour runs the
part above the panel mark to show this drawer in its own hero.

Pure CSS animation inside the SVG, so GitHub plays it in an <img>. With
reduced motion it is a still of the open drawer on the Machine tab.

    python3 docs/assets/hero.py
"""

import math
import os
import random
import sys
from dataclasses import dataclass, field, replace
from pathlib import Path

sys.dont_write_bytecode = True  # leave no __pycache__ in dot-files
if "herokit" not in sys.modules:  # dot-files' build.py has it loaded already
    sys.path[:0] = [p for p in [os.environ.get("HEROKIT") or os.path.expanduser("~/Sites/herokit"), os.path.join(os.environ.get("DOT_FILES", os.path.expanduser("~/Sites/dot-files")), "docs/bar")] if os.path.isdir(p)]
import herokit as kit  # noqa: E402
from herokit.ui import Widget, svg_text, text_width  # noqa: E402
from svgkit import REG  # noqa: E402

APP = Path(__file__).resolve().parents[2]

# ---------------------------------------------------------------- the drawer
# crates/rh-board/src/drawer.rs, widget for widget. The look is bar-anchor's
# with Roundhouse's own stylesheet on top, as the drawer loads it.

LOOK = kit.Look(app_css=APP / "crates/rh-board/src/style.css")
DRAWER_W = 460  # rh-core config.rs: [drawer] width
# [drawer] max_height (0.8) of the height the layer surface gets: the
# screen less waybar's exclusive zone (height 34, margin-bottom 6). Taller
# pages scroll, as the Machine tab does on this desk.
MAX_H = math.floor(0.8 * (1080 - 40))

TABS = ["Machine", "Storage", "Network", "Ports", "Updates"]
_ids = [0]


def uid(stem: str) -> str:
    _ids[0] += 1
    return f"rh-{stem}{_ids[0]}"


# ---- rh-core's words for numbers

def human(b: float) -> str:
    """rh_core::human: 1024-based, one decimal under 10."""
    units = ["B", "K", "M", "G", "T", "P"]
    v, i = float(b), 0
    while v >= 1024 and i < len(units) - 1:
        v /= 1024
        i += 1
    if i == 0:
        return f"{int(b)} B"
    return f"{v:.1f} {units[i]}" if v < 10 else f"{v:.0f} {units[i]}"


def rate(bps: float) -> str:
    """rh_core::collect::net::rate: 1000-based."""
    if bps < 1000:
        return f"{bps:.0f} B/s"
    if bps < 1_000_000:
        return f"{bps / 1000:.0f} kB/s"
    return f"{bps / 1_000_000:.1f} MB/s"


def cores(c: float) -> str:
    """rh_core::model::cores_text."""
    return f"{c:.1f}" if c >= 1 else f"{c:.2f}"


G = 1024 ** 3


# ---- the palette, as draw.rs's Ink reads it

def ink(name: str) -> kit.Color:
    return LOOK.token(name)


def series(i: int) -> kit.Color:
    """Ink::series: two hues, then each lighter, then grey for the rest."""
    a, v, b = ink("accent"), ink("violet"), ink("bright")
    return [a, v, a.mix(b, 0.5), v.mix(b, 0.5)][i] if i < 4 else ink("idle")


def tone(cls: str) -> kit.Color:
    return {"go": ink("go"), "caution": ink("caution"), "stop": ink("stop")}.get(cls, ink("accent"))


def rrect(x, y, w, h, r, c: kit.Color, extra="") -> str:
    r = max(0.0, min(r, w / 2, h / 2))
    return f'<rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}" rx="{r:g}" {c.paint()}{extra}/>'


def hatch(out: list, x, y, w, h, c: kit.Color):
    """draw.rs hatch: a 30% wash with diagonal lines 3 px apart."""
    cid = uid("hatch")
    out.append(f'<clipPath id="{cid}"><rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}"/></clipPath>')
    lines = []
    s = x - h
    while s < x + w:
        lines.append(f"M{s:.1f},{y + h:.1f} L{s + h:.1f},{y:.1f}")
        s += 3
    out.append(f'<g clip-path="url(#{cid})"><rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}" '
               f'{c.with_alpha(0.3).paint()}/><path d="{" ".join(lines)}" fill="none" '
               f'{c.with_alpha(0.95).paint("stroke")} stroke-width="1"/></g>')


def pango(out: list, st, s: str, x, y, align: float, c: kit.Color):
    """draw.rs text(): a Pango layout in the widget's font, its top at y."""
    size = st.font_size
    w = text_width(s, size)
    out.append(svg_text(x - w * align, y + REG.ascent * size, s, size, c))
    return w


# ---- draw.rs's drawing areas

class Area(Widget):
    """A gtk::DrawingArea `height` tall that fills its row."""
    node = "drawingarea"

    def __init__(self, cls, height: float, **kw):
        kw.setdefault("hexpand", True)
        super().__init__(cls, **kw)
        self.h = height

    def content_h(self, ctx, path, w):
        return self.h

    def draw_content(self, ctx, path, x, y, w, h):
        self.paint(ctx.out, ctx.look.style(*path), x, y, w, h)

    def paint(self, out, st, x, y, w, h):
        pass


@dataclass
class GaugeSpec:
    """draw.rs GaugeSpec."""
    min: float = 0.0
    max: float = 100.0
    now: float = 0.0
    warn: float | None = None
    act: float | None = None
    range: tuple | None = None
    fill: bool = False
    tone: str = ""

    def at(self, v):
        return min(1.0, max(0.0, (v - self.min) / max(self.max - self.min, 1e-9)))


def share(frac: float, tone_: str = "") -> GaugeSpec:
    return GaugeSpec(0.0, 1.0, frac, fill=True, tone=tone_)


class Gauge(Area):
    """draw.rs Gauge: the track, where the lamp turns yellow and red, and
    the reading (a fill, or a marker over the last minute's band)."""

    def __init__(self, g: GaugeSpec):
        super().__init__("gauge", 14)
        self.g = g

    def paint(self, out, st, x0, y0, w, h):
        g = self.g
        mid = h / 2
        X = lambda v: x0 + g.at(v) * w  # noqa: E731
        ty, th = y0 + mid - 2, 4
        out.append(rrect(x0, ty, w, th, 2, ink("track")))
        if g.warn is not None:
            end = g.act if g.act is not None else g.max
            if end > g.warn:
                out.append(f'<rect x="{X(g.warn):.1f}" y="{ty:.1f}" width="{X(end) - X(g.warn):.1f}" height="{th}" '
                           f'{ink("caution").with_alpha(0.55).paint()}/>')
        if g.act is not None and g.act < g.max:
            out.append(f'<rect x="{X(g.act):.1f}" y="{ty:.1f}" width="{x0 + w - X(g.act):.1f}" height="{th}" '
                       f'{ink("stop").with_alpha(0.65).paint()}/>')
        if g.fill:
            fw = X(g.now) - x0
            if fw > 0:
                if g.tone == "yield":
                    hatch(out, x0, ty, max(fw, 2), th, ink("accent"))
                else:
                    out.append(rrect(x0, ty, max(fw, 2), th, 2, tone(g.tone)))
            return
        if g.range:
            lo, hi = g.range
            a, b = X(min(lo, g.now)), X(max(hi, g.now))
            out.append(rrect(a - 1, y0 + mid - 5, b - a + 2, 10, 3, ink("accent").with_alpha(0.28)))
        xn = min(max(X(g.now), x0 + 1.5), x0 + w - 1.5)
        out.append(rrect(xn - 3.5, y0, 7, h, 2, ink("tile")))
        out.append(rrect(xn - 1.5, y0 + 1, 3, h - 2, 1.5, tone(g.tone)))


@dataclass
class ChartSpec:
    """draw.rs ChartSpec: points placed 0 (left) to 1 (now), the band's lows
    and highs over an hour or a day, the scale and the heads-up line."""
    points: list
    band: list = field(default_factory=list)
    min: float = 0.0
    max: float = 100.0
    warn: tuple | None = None
    fmt: object = lambda v: f"{v:.0f}%"  # noqa: E731
    axis: tuple = ("1 min ago", "30 s", "now")


class Chart(Area):
    """draw.rs Chart: time along the bottom, the heads-up line, the band or
    the fill, the line, and its high and low labelled where they happened."""

    def __init__(self, c: ChartSpec):
        super().__init__("chart", 112)
        self.c = c

    def paint(self, out, st, x0, y0, w, h):
        c = self.c
        top, bottom = 16, h - 16
        span = max(c.max - c.min, 1e-9)
        Y = lambda v: y0 + bottom - (bottom - top) * min(1.0, max(0.0, (v - c.min) / span))  # noqa: E731
        X = lambda at: x0 + min(1.0, max(0.0, at)) * w  # noqa: E731
        axis = y0 + h - 13
        pango(out, st, c.axis[0], x0, axis, 0, ink("dim"))
        pango(out, st, c.axis[1], x0 + w / 2, axis, 0.5, ink("dim"))
        pango(out, st, c.axis[2], x0 + w, axis, 1, ink("dim"))
        if c.warn:
            yw = Y(c.warn[0])
            out.append(f'<rect x="{x0:.1f}" y="{y0 + top:.1f}" width="{w:.1f}" height="{max(0, yw - y0 - top):.1f}" '
                       f'{ink("caution").with_alpha(0.08).paint()}/>')
            out.append(f'<path d="M{x0:.1f},{yw:.1f} H{x0 + w:.1f}" fill="none" stroke-dasharray="3 3" '
                       f'{ink("caution").with_alpha(0.9).paint("stroke")} stroke-width="1"/>')
            pango(out, st, c.warn[1], x0 + 2, max(y0, yw - 14), 0, ink("caution"))
        pts = c.points
        line = " L".join(f"{X(a):.1f},{Y(v):.1f}" for a, v in pts)
        if len(c.band) >= 2:
            edge = [f"{X(a):.1f},{Y(hi):.1f}" for a, lo, hi in c.band]
            edge += [f"{X(a):.1f},{Y(lo):.1f}" for a, lo, hi in reversed(c.band)]
            out.append(f'<path d="M{" L".join(edge)} Z" {ink("accent").with_alpha(0.22).paint()}/>')
        else:
            out.append(f'<path d="M{X(pts[0][0]):.1f},{y0 + bottom:.1f} L{line} L{X(pts[-1][0]):.1f},{y0 + bottom:.1f} Z" '
                       f'{ink("accent").with_alpha(0.14).paint()}/>')
        out.append(f'<path d="M{line}" fill="none" {ink("accent").paint("stroke")} stroke-width="1.6" '
                   f'stroke-linejoin="round"/>')
        if len(c.band) >= 2:
            lows, highs = [(a, lo) for a, lo, hi in c.band], [(a, hi) for a, lo, hi in c.band]
        else:
            lows = highs = pts
        hi = max((p for p in highs if p[0] >= 0), key=lambda p: p[1])
        lo = min((p for p in lows if p[0] >= 0), key=lambda p: p[1])
        align = lambda px: 1.0 if px - x0 > w * 0.8 else 0.0 if px - x0 < w * 0.2 else 0.5  # noqa: E731
        if hi[1] > lo[1]:
            lx, ly = X(lo[0]), Y(lo[1])
            out.append(f'<circle cx="{lx:.1f}" cy="{ly:.1f}" r="2.5" {ink("dim").paint()}/>')
            pango(out, st, f"low {c.fmt(lo[1])}", lx, min(ly + 4, y0 + bottom - 2), align(lx), ink("dim"))
        hx, hy = X(hi[0]), Y(hi[1])
        out.append(f'<circle cx="{hx:.1f}" cy="{hy:.1f}" r="2.5" {ink("bright").paint()}/>')
        pango(out, st, f"high {c.fmt(hi[1])}", hx, max(y0, hy - 15), align(hx), ink("bright"))


class Split(Area):
    """draw.rs Split: a bar split into parts, a hairline between them, the
    rest of it empty track. Parts are (share, color index, hatched)."""

    def __init__(self, parts, height):
        super().__init__([], height)
        self.parts = parts

    def paint(self, out, st, x0, y0, w, h):
        cid = uid("split")
        out.append(f'<clipPath id="{cid}">{rrect(x0, y0, w, h, 4, ink("track"))}</clipPath><g clip-path="url(#{cid})">')
        out.append(f'<rect x="{x0:.1f}" y="{y0:.1f}" width="{w:.1f}" height="{h:.1f}" {ink("track").paint()}/>')
        x = x0
        for frac, color, hatched in self.parts:
            pw = max(min(1.0, frac) * w, 2.0 if frac > 0 else 0.0)
            if hatched:
                hatch(out, x, y0, pw, h, series(color))
            else:
                out.append(f'<rect x="{x:.1f}" y="{y0:.1f}" width="{pw:.1f}" height="{h:.1f}" {series(color).paint()}/>')
            x += pw
            out.append(f'<rect x="{x:.1f}" y="{y0:.1f}" width="1" height="{h:.1f}" {ink("tile").paint()}/>')
            x += 1
        out.append("</g>")


def key(names) -> kit.Label:
    """The key under a split bar (key_markup): a swatch before each name,
    `names` as (text, color index or None for empty track)."""
    spans = []
    for i, (n, c) in enumerate(names):
        if i:
            # key_markup's em space and a space; the embedded font has no
            # U+2003, so three of its spaces stand in (1.8 em for 1.6).
            spans.append(("   ",))
        spans.append(("\u25a0", (ink("track") if c is None else series(c)).hex))
        spans.append((f"\u00a0{n}",))
    return kit.Label(spans, "key", wrap=True)


def log_share(b: float) -> float:
    return 0.0 if b < 1 else min(1.0, max(0.03, (math.log10(b) - 2) / 6))


@dataclass(frozen=True)
class Flow:
    name: str
    down: float
    up: float


class Traffic(Area):
    """draw.rs Traffic: download to the left of each app's name, upload to
    the right, on one log scale."""

    def __init__(self, flows):
        super().__init__("traffic", 16 + len(flows) * 30)
        self.flows = flows

    def paint(self, out, st, x0, y0, w, h):
        name_w = min(w * 0.34, 150)
        le, rs = x0 + (w - name_w) / 2, x0 + (w + name_w) / 2
        bar_w = le - x0 - 4
        pango(out, st, "\u2193 download", le - 4, y0, 1, ink("dim"))
        pango(out, st, "upload \u2191", rs + 4, y0, 0, ink("dim"))
        for i, f in enumerate(self.flows):
            y = y0 + 16 + i * 30
            dw, uw = log_share(f.down) * bar_w, log_share(f.up) * bar_w
            if dw:
                out.append(rrect(le - 4 - dw, y + 3, dw, 9, 2, ink("accent")))
            if uw:
                out.append(rrect(rs + 4, y + 3, uw, 9, 2, ink("violet")))
            pango(out, st, f.name, le + name_w / 2, y, 0.5, ink("bright"))
            pango(out, st, rate(f.down), le - 4, y + 14, 1, ink("dim"))
            pango(out, st, rate(f.up), rs + 4, y + 14, 0, ink("dim"))


# ---- widgets.rs and drawer.rs's building blocks

class Divided(kit.Box):
    """A vital after the first: `.vital + .vital` draws a hairline above it
    (a sibling selector herokit's CSS reader skips)."""

    def height(self, ctx, path, w):
        return super().height(ctx, path, w) + 1

    def draw(self, ctx, path, x, y, w, h):
        ctx.out.append(f'<rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="1" '
                       f'{ink("fg").with_alpha(0.05).paint()}/>')
        super().draw(ctx, path, x, y + 1, w, h - 1)


def vital(name: str, read: str, spec: GaugeSpec, tone_="", picked=False, first=False, spot=None):
    """widgets.rs Vital: its name and reading on a line, its gauge under
    them; the picked one is the one charted."""
    top = kit.HBox([kit.Label(name, "v-name", hexpand=True, ellipsize=True),
                    kit.Label(read, ["v-read", "num"] + ([tone_] if tone_ else []), xalign=1.0)], 8)
    cls = ["vital"] + (["picked"] if picked else [])
    if first:
        return kit.VBox([top, Gauge(spec)], 2, cls, spot=spot)
    return Divided("v", [top, Gauge(spec)], 2, cls, spot=spot)


def card(title: str, aside: str, children, cls=(), head_extra=(), spot=None):
    """drawer.rs card(): a title and an aside in .t-label, then the body."""
    head = kit.HBox([kit.Label(title, "t-label", hexpand=True),
                     kit.Label(aside, "t-label") if aside else kit.Space(hexpand=False), *head_extra], 6)
    return kit.VBox([head, *children], 2, ["card", *cls], spot=spot)


@dataclass(frozen=True)
class Row:
    """widgets.rs RowData."""
    name: str
    detail: str = ""
    right: str = ""
    right_class: str = ""
    gauge: GaugeSpec | None = None
    head: bool = False
    dim: bool = False


def row(r: Row):
    """widgets.rs Row: name, detail and the right-hand reading, a gauge under."""
    top = kit.HBox([kit.Label(r.name, [":first-child"], ellipsize=True),
                    kit.Label(r.detail, "detail", hexpand=True, ellipsize=True),
                    kit.Label(r.right, ["right", "num"] + ([r.right_class] if r.right_class else []), xalign=1.0)], 8)
    cls = ["row"] + (["head"] if r.head else []) + (["dim"] if r.dim else [])
    return kit.VBox([top, Gauge(r.gauge) if r.gauge else None], 3, cls)


def rows(items):
    return kit.VBox([row(r) for r in items], 0)


def fold(title: str, summary: str, aside: str, spot=None):
    """widgets.rs Fold, closed: its title, a summary, an aside and a chevron."""
    line = kit.HBox([kit.Label(title), kit.Label(summary, ["detail", "num"], hexpand=True, ellipsize=True),
                     kit.Label(aside, ["right", "num"]), kit.Label("\u203a", "chevron")], 8)
    return kit.VBox([kit.Button(line, "fold-head", spot=spot)], 0, "fold")


class HopDot(kit.Label):
    """A stop's circle: `.hop-dot`, dashed while nobody checks it (a dashed
    border herokit's decorate doesn't draw)."""

    def __init__(self, glyph, dashed):
        super().__init__(glyph, "hop-dot", xalign=0.5, halign="center")
        self.dashed = dashed

    def draw(self, ctx, path, x, y, w, h):
        if not self.dashed:
            return super().draw(ctx, path, x, y, w, h)
        st = self.style(ctx, path)
        c = ink("hint")
        ctx.out.append(f'<circle cx="{x + w / 2:.1f}" cy="{y + h / 2:.1f}" r="{min(w, h) / 2 - 1:.1f}" fill="none" '
                       f'{c.paint("stroke")} stroke-width="2" stroke-dasharray="3 2"/>')
        t, r, b, l = self.frame(st)
        self.draw_content(ctx, path + (self.css(),), x + l, y + t, w - l - r, h - t - b)


class Wire(kit.Box):
    """The line between two stops: solid, or dashed past what is checked."""

    def __init__(self, state):
        super().__init__("h", [], 0, ["wire", state], hexpand=True, valign="start")
        self.state = state

    def draw(self, ctx, path, x, y, w, h):
        if self.state != "off":
            return super().draw(ctx, path, x, y, w, h)
        m = self.style(ctx, path).margin
        ctx.out.append(f'<path d="M{x:.1f},{y + m[0] + 1:.1f} H{x + w:.1f}" fill="none" '
                       f'{ink("hint").paint("stroke")} stroke-width="2" stroke-dasharray="4 3"/>')


HOP = {  # HopState: its class, dot and words
    "up": ("go", "\u2713"), "down": ("stop", "\u2715"), "unchecked": ("off", "?"),
}


def hops(states):
    """drawer.rs Hops: here, the router, the internet and DNS as a path."""
    kids = []
    for i, (name, state, words) in enumerate(states):
        cls, glyph = HOP[state]
        if i:
            kids.append(Wire(cls))
        kids.append(kit.VBox([HopDot(glyph, cls == "off"), kit.Label(name, "hop-name", halign="center"),
                              kit.Label(words, ["hop-sub", "num"], halign="center")], 2, ["hop", cls]))
    return kit.HBox(kids, 0, "hops")


class Scroller(Widget):
    """The gtk::ScrolledWindow round the pages: as tall as its page up to
    what the panel leaves it, the rest scrolled out of sight."""
    node = "scrolledwindow"

    def __init__(self, child):
        super().__init__()
        self.child, self.limit, self.natural = child, None, 0.0

    def content_nat(self, ctx, path):
        return self.child.nat_w(ctx, path)

    def content_h(self, ctx, path, w):
        self.natural = self.child.height(ctx, path, w)
        return self.natural if self.limit is None else min(self.natural, self.limit)

    def draw_content(self, ctx, path, x, y, w, h):
        cid = uid("scroll")
        ctx.out.append(f'<clipPath id="{cid}"><rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}"/></clipPath>'
                       f'<g clip-path="url(#{cid})">')
        self.child.draw(ctx, path, x, y, w, self.child.height(ctx, path, w))
        ctx.out.append("</g>")


# ---------------------------------------------------------------- the data
# What FROSTYARCH's drawer showed for this desk: numbers and words as the
# real drawer printed them under GTK broadway (`rh daemon` in a scratch
# runtime directory sampling this machine), with the apps the canonical
# desk runs.

HOST, SUB = "FROSTYARCH", "up 5h 47m \u00b7 linux 7.3.8"
THREADS = 16
CPU_APPS = [("T3code-agents", 0.98, False), ("Chrome", 0.31, False), ("Slack", 0.12, False), ("Neovide", 0.08, False)]
CPU_REST = (9, 0.14)


def wobble(seed, n, base, spread, smooth=0.75):
    """A steady made-up minute: `n` samples around `base`."""
    rnd, v, out = random.Random(seed), 0.0, []
    for _ in range(n):
        v = v * smooth + rnd.uniform(-1, 1) * spread * (1 - smooth) * 2.2
        out.append(base + v)
    return out


def minute(values):
    """widgets.rs place(): one sample a second, the oldest at the left edge."""
    n = len(values)
    return [(1 - (n - 1 - i) / 60, v) for i, v in enumerate(values)]


TEMP = [67 + 9 * math.exp(-((i - 34) / 5) ** 2) - 0.08 * i + d for i, d in enumerate(wobble(3, 61, 0, 2.2))]
MEMORY = wobble(5, 61, 31.8, 1.1, 0.85)


def day_trend():
    """A day of memory as the daemon keeps it: sixty stretches of 24 min,
    each with its mean, low and high. Low overnight, up with the morning's
    work, a build around noon."""
    rnd, out = random.Random(9), []
    for i in range(60):
        hour = (14.53 - 24 + (i + 0.5) * 0.4) % 24
        busy = 1 / (1 + math.exp(-(hour - 8.6) * 2.2)) / (1 + math.exp((hour - 23.2) * 1.6))
        mean = 19 + 12 * busy + 9 * math.exp(-((hour - 12.2) / 0.7) ** 2) + rnd.uniform(-0.8, 0.8)
        lo, hi = mean - rnd.uniform(0.6, 2.2) - 2 * busy, mean + rnd.uniform(0.6, 2.4) + 3 * busy
        out.append(((i + 0.5) / 60, mean, lo, hi))
    return out


DAY = day_trend()


@dataclass(frozen=True)
class Machine:
    """The Machine tab: the lamp, the chart's reading and reach."""
    level: str = "calm"  # calm or act (memory is stalling)
    metric: str = "temp"  # temp or memory
    span: str = "1m"  # 1m, 1h or 24h


def chart(m: Machine) -> tuple[str, ChartSpec]:
    if m.metric == "temp":
        return "CPU TEMP \u00b7 LAST MINUTE", ChartSpec(
            minute(TEMP), min=30, max=max(95, max(TEMP)), warn=(85, "heads-up 85\u00b0C"),
            fmt=lambda v: f"{v:.0f}\u00b0C")
    if m.span == "24h":
        return "MEMORY \u00b7 LAST DAY", ChartSpec([(a, v) for a, v, lo, hi in DAY],
                                                    band=[(a, lo, hi) for a, v, lo, hi in DAY],
                                                    axis=("24 h ago", "12 h", "now"))
    values = MEMORY if m.level == "calm" else [96 - 0.4 * abs(i - 50) ** 0.5 for i in range(61)]
    return "MEMORY \u00b7 LAST MINUTE", ChartSpec(minute(values))


def machine_page(m: Machine):
    act = m.level == "act"
    kids = []
    if act:
        # The reasons behind the lamp, each a link to its tab, with Ack.
        reason = "everything is stalling on memory (22% of the last 10 s)"
        line = kit.HBox([kit.Button(kit.Label(reason, wrap=True), hexpand=True, spot="reason"),
                         kit.Button("Ack", "ack", valign="center", spot="ack")], 6)
        kids.append(kit.VBox([kit.VBox([line], 0)], 2, ["verdict", "stop"]))
    else:
        kids.append(kit.Label(f"Calm. Nothing is waiting on CPU, memory or disk. Busiest is {CPU_APPS[0][0]}, "
                              f"{cores(CPU_APPS[0][1])} of {THREADS} cores.", "summary", wrap=True))
    used, total = (55.2 if act else 19.1) * G, 60.4 * G
    pct = used / total * 100
    mem_read = f"{human(used)} of {human(total)} \u00b7 swap {human(2.4 * G if act else 68 * 1024)}"
    wait = ("on memory 22.4%", "stop", GaugeSpec(0, 25, 22.4, warn=10, range=(14.8, 24.1), tone="stop")) if act else \
        ("nothing waits", "", GaugeSpec(0, 25, 0.4, range=(0.2, 3.9)))
    picked = m.metric
    vitals = kit.VBox([
        vital("CPU", "43% \u00b7 5.1 GHz" if act else "11% \u00b7 5.2 GHz",
              GaugeSpec(0, 100, 43 if act else 11, range=(31, 58) if act else (5, 29)), first=True, spot="vital:cpu"),
        vital("CPU temp", f"{TEMP[-1]:.0f}\u00b0C \u00b7 limit 95",
              GaugeSpec(30, 95, TEMP[-1], warn=85, range=(min(TEMP), max(TEMP))), picked=picked == "temp",
              spot="vital:temp"),
        vital("GPU \u00b7 RTX 3080", "9% \u00b7 56\u00b0C \u00b7 2.4 G of 10 G", GaugeSpec(0, 100, 9, range=(5, 34)),
              spot="vital:gpu"),
        vital("Memory", mem_read, GaugeSpec(0, 100, pct, act=95, range=(pct - 1.2, pct + 0.6), tone="go"),
              picked=picked == "memory", spot="vital:memory"),
        vital("Waiting", wait[0], wait[2], tone_=wait[1], spot="vital:waiting"),
        vital("Network \u00b7 eno1", f"\u2193 {rate(34_000)} \u2191 {rate(14_000)} \u00b7 0%",
              GaugeSpec(0, 312.5e6, 34_000, range=(9_000, 1.21e6)), spot="vital:network"),
    ], 0, ["card", "vitals"])
    title, spec = chart(m)
    seg = kit.HBox([kit.Button(s, [":checked"] if s == m.span else [], spot=f"span:{s}") for s in ("1m", "1h", "24h")],
                   2, "seg")
    chart_card = card(title, "", [Chart(spec)], head_extra=[seg])
    live = sum(c for _, c, _ in CPU_APPS) + CPU_REST[1]
    parts = [(c / THREADS, i, y) for i, (_, c, y) in enumerate(CPU_APPS)] + [(CPU_REST[1] / THREADS, 4, False)]
    names = [(f"{n} {cores(c)}{' yields' if y else ''}", i) for i, (n, c, y) in enumerate(CPU_APPS)]
    names.append((f"{CPU_REST[0]} more {cores(CPU_REST[1])}", 4))
    cpu_card = card("CPU BY APP", f"{cores(live)} OF {THREADS} CORES", [Split(parts, 14), key(names)])
    busy = " \u00b7 ".join([f"{n} {cores(c)}" for n, c, _ in CPU_APPS if c >= 0.05][:3])
    folds = kit.VBox([
        fold("Cores and apps", busy, f"{THREADS} threads"),
        fold("Memory by app", "Chrome 5.1 G", "8 apps", spot="fold:memory"),
        fold("Audio", "Scarlett Solo 4th Gen \u00b7 playing", "21.3 ms"),
        fold("Fans", "RTX 3080 0%", ""),
    ], 6)
    return kit.VBox(kids + [vitals, chart_card, cpu_card, folds], 8)


def network_page():
    way = card("WAY OUT", "", [
        hops([("here", "up", "up"), ("router", "up", "0.2 ms"), ("internet", "unchecked", "not checked"),
              ("DNS", "unchecked", "not checked")]),
        kit.Label("via 192.168.1.1 on eno1 \u00b7 IPv4 only \u00b7 untested past the router", "route-line", wrap=True),
        rows([Row("Public IP", "hidden", "NAT keeps ports")]),
        kit.Button("Show public IP", "line-button", spot="ip"),
    ])
    links = card("LINKS", "", [rows([
        Row("eno1", "2.5 Gb/s", f"\u2193 {rate(56_000)} \u2191 {rate(59_000)} \u00b7 0%", gauge=share(0.0002, "go")),
        Row("wlp8s0", "Wi-Fi \u00b7 down"),
    ])])
    flows = [Flow("Chrome", 1.24e6, 41_000), Flow("Spotify", 322_000, 3_100), Flow("T3code-agents", 23_000, 46_000),
             Flow("Slack", 2_400, 900)]
    apps = card("APPS", "TCP \u00b7 LOG SCALE", [
        Traffic(flows),
        kit.Label("Connected, idle: Steam 3 TCP \u00b7 T3Code 2 TCP \u00b7 Discord 2 TCP \u00b7 system 1 TCP", "key",
                  wrap=True),
    ])
    conns = fold("Connections", "every app's peers, by address", "9 apps \u00b7 31 peers")
    return kit.VBox([way, links, apps, conns], 8)


DISKS = [  # (model, device, used, temp, limit, filesystems as (mount, fstype, used, total))
    ("Sabrent", "nvme0n1", 35, 75, [("/ +1", "btrfs", 279 * G, 1.87 * 1024 * G), ("/boot", "vfat", 420 * 1024 ** 2, 2 * G)]),
    ("Samsung SSD 990 PRO 2TB", "nvme1n1", 49, 82, [("/scratch +1", "ext4", 103 * G, 1.8 * 1024 * G)]),
    ("Samsung SSD 990 PRO 2TB", "nvme2n1", 48, 82, [("/data +1", "btrfs", 164 * G, 1.8 * 1024 * G)]),
]


def storage_page():
    sizes = [sum(f[2] for f in fs) for _, _, _, _, fs in DISKS]
    totals = [sum(f[3] for f in fs) for _, _, _, _, fs in DISKS]
    used, total = sum(sizes), sum(totals)
    parts = [(s / total, min(i, 4), False) for i, s in enumerate(sizes)]
    names = [(f"{m} {human(s)}", min(i, 4)) for i, ((m, *_), s) in enumerate(zip(DISKS, sizes))] + [("free", None)]
    space = card("LOCAL SPACE", f"{human(total - used)} FREE OF {human(total)}", [Split(parts, 16), key(names)])
    items = []
    for model, dev, temp, limit, fs in DISKS:
        items.append(Row(model, dev, f"{temp}\u00b0C \u00b7 limit {limit}", "go", head=True,
                         gauge=GaugeSpec(20, limit, temp, warn=limit - 10)))
        for mount, fstype, u, t in fs:
            items.append(Row(mount, fstype, f"{human(u)} of {human(t)} \u00b7 {u / t * 100:.0f}%",
                             gauge=GaugeSpec(0, 100, u / t * 100, warn=85, act=95, fill=True)))
    items.append(Row("192.168.1.51 \u00b7 private", "network share", head=True))
    items.append(Row("~/Rime", "cifs \u00b7 2 ms", f"{human(275 * G)} of {human(6.2 * 1024 * G)} \u00b7 4%",
                     gauge=GaugeSpec(0, 100, 4.3, warn=85, act=95, fill=True)))
    return kit.VBox([space, card("DISKS AND SHARES", "", [rows(items)])], 8)


def panel(tab="Machine", m: Machine = Machine()) -> kit.Drawn:
    act = m.level == "act"
    header = kit.header(HOST, sub=SUB, status="stop" if act else "go", chip="needs you" if act else "calm")
    page = {"Machine": lambda: machine_page(m), "Network": network_page, "Storage": storage_page}[tab]()
    scroller = Scroller(page)
    footer = kit.footer([("1-5", "tabs"), ("Esc", "close \u00b7 Arch Linux")])
    p = kit.Panel(LOOK, "roundhouse", DRAWER_W, [header, kit.tabs(TABS, tab), scroller, footer], spacing=10)
    d = p.draw()
    if d.h > MAX_H:
        scroller.limit = scroller.natural - (d.h - MAX_H)
        d = p.draw()
    return d


# The looks the story shows, and the dot-files tour's two: the lamp calm,
# and lit red because memory stalls.
CALM, MEMORY_MIN, MEMORY_DAY, ACT = Machine(), Machine(metric="memory"), Machine(metric="memory", span="24h"), \
    Machine(level="act")
PANELS = {
    "calm": lambda: panel("Machine", CALM),
    "memory": lambda: panel("Machine", MEMORY_MIN),
    "day": lambda: panel("Machine", MEMORY_DAY),
    "network": lambda: panel("Network"),
    "storage": lambda: panel("Storage"),
    "act": lambda: panel("Machine", ACT),
}


def draw_drawer(state: str):
    """One look of the drawer for dot-files' tour: (svg, height, spots),
    spots as (x, y, w, h) in the drawer's own coordinates."""
    d = PANELS[state]()
    return d.svg, d.h, d.spots


def center(spot):
    x, y, w, h = spot
    return x + w / 2, y + h / 2


# ---- end of the panel ----
# dot-files' bar hero (docs/bar/apps.py) runs everything above this line
# to draw the panel in its own tour, so keep the panel's code above it and
# the story below it.

T = 14.0  # loop seconds
CLICK_LAMP, OPEN = 1.0, 1.08
CLICK_MEMORY = 3.7
CLICK_DAY = 5.3
LAG = 0.12  # a click, then the drawer draws again (the day: asked of the daemon)
CLICK_NETWORK = 7.2
CLICK_STORAGE = 9.5
CLICK_OUT = 11.8
STILL = 2.8  # reduced motion: the drawer open on the Machine tab

# The README's alt text says the same.
ALT = (
    "A dark desktop under a floating Gantry bar of frosted pills, whose Roundhouse gauge shows three calm frost rings. A click on it springs "
    "the Roundhouse drawer out of it and the view rises with it: FROSTYARCH, calm, a sentence saying nothing is "
    "waiting and T3code-agents is busiest, then CPU, CPU temperature, GPU, memory, waiting and network each on a "
    "gauge with its last minute's low and high, the CPU temperature charted under them with its heads-up line, "
    "and CPU by app split into one bar. A click on Memory charts memory instead, and a click on 24h shows the last "
    "day as a band. The Network tab shows the way out from here to the router, with the internet and DNS not "
    "checked, the public IP hidden behind a button, the links, and each app's download and upload on a log scale. "
    "The Storage tab splits all local space by disk and lists each drive's temperature against its limit and its "
    "filesystems' fill. A click outside closes the drawer and the view comes back down to the bar."
)

hero = kit.Hero(T, STILL, ALT, changes={
    "custom/tannoy": [(0.0, "stopped")],
})

calm, mem_min, mem_day = PANELS["calm"](), PANELS["memory"](), PANELS["day"]()
network, storage = PANELS["network"](), PANELS["storage"]()
drawer = hero.panel("custom/roundhouse", [(0.0, calm), (CLICK_MEMORY + LAG, mem_min), (CLICK_DAY + LAG, mem_day),
                                          (CLICK_NETWORK + LAG, network), (CLICK_STORAGE + LAG, storage)],
                    OPEN, CLICK_OUT + 0.05)

# The camera, a faithful crop of the 1920x1080 desk at 1:1: the bar from
# the song's pill to the clock's, both whole, then up with the drawer to its
# header (it stands taller than the picture, so the bar leaves it) and
# centered on it, and down again as it closes.
VW = 1200
VH = VW * kit.CANVAS_H / kit.CANVAS_W
VX_BAR, VX_DRAWER = 720, drawer.x + DRAWER_W / 2 - VW / 2


def above(d: kit.Drawn) -> kit.View:
    """The view with a look's header 24 px below its top edge."""
    return kit.View(VX_DRAWER, drawer.bottom - d.h - 24, VW)


low = kit.View(VX_BAR, 1080 - VH, VW)
hero.view(low)
hero.view(above(calm), OPEN + 0.1)
hero.view(above(network), CLICK_NETWORK + LAG)
hero.view(above(storage), CLICK_STORAGE + LAG)
hero.view(low, CLICK_OUT - 0.1)

hero.click(CLICK_LAMP, "custom/roundhouse")
hero.click(CLICK_MEMORY, drawer.point("vital:memory", CLICK_MEMORY))
hero.click(CLICK_DAY, drawer.point("span:24h", CLICK_DAY))
hero.press(drawer, "span:24h", CLICK_DAY, rx=5)
# A shorter page drops the header (the drawer hangs from the bar); the
# camera follows it down, and so does the mouse, back onto the tab.
for t, tab in ((CLICK_NETWORK, "tab:network"), (CLICK_STORAGE, "tab:storage")):
    hero.click(t, drawer.point(tab, t))
    hero.press(drawer, tab, t)
    hero.hover(t + LAG + kit.scene.MOVE + 0.25, drawer.point(tab, t + LAG + 0.05))
hero.click(CLICK_OUT, (drawer.x + DRAWER_W + 150, drawer.bottom - storage.h + 140))
hero.rest = hero.to_canvas((VX_BAR + 700, 1080 - VH + 300), 0)

out = hero.render()
Path(__file__).with_name("hero.svg").write_text(out, encoding="utf-8")
print(f"wrote hero.svg ({len(out) // 1024} KB); drawer {DRAWER_W}x{calm.h:.0f} at ({drawer.x:.0f}, "
      f"{drawer.bottom - calm.h:.0f}); network {network.h:.0f}, storage {storage.h:.0f}")
