//! The waybar line: one lamp glyph (and a pinned number, if asked for) with
//! a class that follows the lamp so the bar's CSS can color it.

use rh_core::config::Config;
use rh_core::model::{Level, Snapshot};
use rh_core::protocol::BarLine;
use std::fmt::Write as _;

fn push_printable_escaped(out: &mut String, s: &str) {
    let clean = rh_core::printable_cow(s);
    let mut start = 0;
    for (i, b) in clean.bytes().enumerate() {
        let rep = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            _ => continue,
        };
        out.push_str(&clean[start..i]);
        out.push_str(rep);
        start = i + 1;
    }
    out.push_str(&clean[start..]);
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_printable_escaped(&mut out, s);
    out
}

/// The glyph for a lamp level, falling back to `bar.icon`. A recording
/// session's glyph wins while the lamp is calm.
pub fn icon(cfg: &Config, level: Level, session: bool) -> String {
    let b = &cfg.bar;
    let pick = match level {
        Level::Calm if session => b.icon_session.as_ref(),
        Level::Calm => None,
        Level::HeadsUp => b.icon_heads_up.as_ref(),
        Level::Act => b.icon_act.as_ref(),
    };
    pick.unwrap_or(&b.icon).clone()
}

/// CPU, memory and GPU use for a bar that draws them, 0 to 1. One without a
/// reading is -1, which a Gantry from before it knew that draws as nearly
/// empty; a null would have it drop the whole line.
fn rings(snap: &Snapshot) -> Vec<f64> {
    let m = &snap.machine;
    let of = |pct: Option<f32>| match pct {
        Some(p) if p.is_finite() => (f64::from(p.clamp(0.0, 100.0))).round() / 100.0,
        _ => -1.0,
    };
    vec![
        of(Some(m.cpu.usage)),
        of((m.memory.total > 0).then(|| m.memory.used_pct())),
        of(m.gpus.first().and_then(|g| g.usage)),
    ]
}

fn push_line(out: &mut String, first: &mut bool) {
    if !*first {
        out.push('\n');
    }
    *first = false;
}

pub fn line(snap: &Snapshot, cfg: &Config) -> BarLine {
    if snap.lamp.blind {
        return offline_with(
            cfg,
            "Nothing on this machine can be read, so the lamp cannot say how it is",
        );
    }
    let mut text = icon(cfg, snap.lamp.level, snap.session.is_some());
    let m = &snap.machine;
    let gpu = m.gpus.first();
    match cfg.bar.pin.as_str() {
        "cpu.temp" => {
            if let Some(t) = m.cpu.temp {
                let _ = write!(text, " {t:.0}°");
            }
        }
        "cpu" => {
            let _ = write!(text, " {:.0}%", m.cpu.usage);
        }
        "memory" => {
            let _ = write!(text, " {:.0}%", m.memory.used_pct());
        }
        "gpu.temp" => {
            if let Some(t) = gpu.and_then(|g| g.temp) {
                let _ = write!(text, " {t:.0}°");
            }
        }
        "gpu" => {
            if let Some(u) = gpu.and_then(|g| g.usage) {
                let _ = write!(text, " {u:.0}%");
            }
        }
        _ => {}
    }
    let level = snap.lamp.level;
    let mut tooltip = String::with_capacity(256);
    let mut line_buf = String::with_capacity(128);
    let mut first = true;
    if level == Level::Calm {
        push_line(&mut tooltip, &mut first);
        tooltip.push_str("All calm");
    } else {
        for r in &snap.lamp.reasons {
            push_line(&mut tooltip, &mut first);
            tooltip.push_str("• ");
            push_printable_escaped(&mut tooltip, &r.text);
        }
    }
    for r in &snap.lamp.acked {
        push_line(&mut tooltip, &mut first);
        tooltip.push_str("Acknowledged: ");
        push_printable_escaped(&mut tooltip, &r.text);
    }
    if let Some(s) = &snap.session {
        push_line(&mut tooltip, &mut first);
        line_buf.clear();
        let _ = write!(
            line_buf,
            "Recording session · {}{}",
            rh_core::duration(snap.now - s.since),
            if snap.dropouts_watched() {
                " · watching for dropouts"
            } else {
                ""
            }
        );
        push_printable_escaped(&mut tooltip, &line_buf);
    }
    if let Some(e) = &snap.config_error {
        push_line(&mut tooltip, &mut first);
        tooltip.push_str("Config problem: ");
        push_printable_escaped(&mut tooltip, &rh_core::config::first_problem(e));
    }
    if !snap.lamp.unwatched.is_empty() {
        push_line(&mut tooltip, &mut first);
        tooltip.push_str("Not watched: ");
        for (i, u) in snap.lamp.unwatched.iter().enumerate() {
            if i > 0 {
                tooltip.push_str(", ");
            }
            push_printable_escaped(&mut tooltip, u);
        }
    }
    if !snap.remotes.is_empty() {
        push_line(&mut tooltip, &mut first);
        tooltip.push_str("Fleet: ");
        for (i, h) in snap.remotes.iter().enumerate() {
            if i > 0 {
                tooltip.push_str(" · ");
            }
            let state = if h.unseen {
                "not seen"
            } else if !h.online {
                if h.ever || h.overdue {
                    "offline"
                } else {
                    "pending"
                }
            } else if h.blind {
                "blind"
            } else if h.stale {
                "stale"
            } else {
                h.level.as_str()
            };
            push_printable_escaped(&mut tooltip, &h.name);
            tooltip.push(' ');
            tooltip.push_str(state);
        }
    }
    push_line(&mut tooltip, &mut first);
    push_line(&mut tooltip, &mut first);
    let t = &cfg.lamp;
    line_buf.clear();
    let _ = write!(line_buf, "CPU {:.0}%", m.cpu.usage);
    if let Some(temp) = m.cpu.temp {
        let _ = write!(line_buf, " · {}", t.cpu_temp(m.cpu.temp_limit).show(temp));
    }
    push_printable_escaped(&mut tooltip, &line_buf);
    push_line(&mut tooltip, &mut first);
    line_buf.clear();
    let _ = write!(
        line_buf,
        "Memory {} / {}",
        rh_core::human(m.memory.used()),
        rh_core::human(m.memory.total)
    );
    push_printable_escaped(&mut tooltip, &line_buf);
    if let Some(g) = gpu {
        push_line(&mut tooltip, &mut first);
        push_printable_escaped(&mut tooltip, &g.name);
        line_buf.clear();
        if let Some(u) = g.usage {
            let _ = write!(line_buf, " {u:.0}%");
        }
        if let Some(temp) = g.temp {
            let _ = write!(line_buf, " · {}", t.gpu_temp(g.temp_limit).show(temp));
        }
        push_printable_escaped(&mut tooltip, &line_buf);
    }
    BarLine {
        rings: rings(snap),
        text,
        class: level.as_str().into(),
        alt: level.as_str().into(),
        tooltip,
    }
}

/// What the bar shows while the daemon cannot be reached, with a specific reason.
pub fn offline_with(cfg: &Config, reason: &str) -> BarLine {
    BarLine {
        text: cfg
            .bar
            .icon_offline
            .clone()
            .unwrap_or_else(|| cfg.bar.icon.clone()),
        class: "offline".into(),
        alt: "offline".into(),
        tooltip: escape(reason),
        rings: vec![],
    }
}

/// What the bar shows while the daemon cannot be reached.
pub fn offline(cfg: &Config) -> BarLine {
    offline_with(cfg, "Roundhouse daemon is not running")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rh_core::model::Reason;

    #[test]
    fn calm_line_is_just_the_lamp() {
        let mut s = Snapshot::default();
        s.machine.cpu.temp = Some(54.4);
        s.machine.cpu.temp_limit = Some(95.0);
        let l = line(&s, &Config::default());
        assert_eq!(l.text, Config::default().bar.icon);
        assert_eq!(l.class, "calm");
        assert!(l.tooltip.starts_with("All calm"));
        assert!(l.tooltip.contains("CPU 0% · 54 / 95°C"));
        // No memory total and no GPU: neither has a reading.
        assert_eq!(l.rings, [0.0, -1.0, -1.0]);
        s.machine.memory.total = 200;
        s.machine.memory.available = 150;
        s.machine.gpus.push(rh_core::model::Gpu {
            usage: Some(40.4),
            ..Default::default()
        });
        assert_eq!(line(&s, &Config::default()).rings, [0.0, 0.25, 0.4]);
        assert!(offline(&Config::default()).rings.is_empty());
    }

    #[test]
    fn a_config_problem_reaches_the_tooltip() {
        let s = Snapshot {
            config_error: Some(
                "lamp.disk_wran: unknown field `disk_wran`, expected one of `a`".into(),
            ),
            ..Default::default()
        };
        let l = line(&s, &Config::default());
        assert!(l
            .tooltip
            .contains("Config problem: lamp.disk_wran: unknown field `disk_wran`\n"));
    }

    #[test]
    fn a_blind_lamp_is_not_calm() {
        let mut s = Snapshot::default();
        s.lamp.blind = true;
        let l = line(&s, &Config::default());
        assert_eq!(l.class, "offline");
        assert!(!l.tooltip.contains("calm"));
    }

    #[test]
    fn pins_a_number() {
        let mut s = Snapshot::default();
        s.machine.cpu.temp = Some(54.4);
        let mut cfg = Config::default();
        cfg.bar.pin = "cpu.temp".into();
        assert!(line(&s, &cfg).text.ends_with(" 54°"));
    }

    #[test]
    fn reasons_reach_the_tooltip() {
        let mut s = Snapshot::default();
        s.lamp.level = Level::Act;
        s.lamp.reasons.push(Reason {
            level: Level::Act,
            text: "/ is 96% full & <rising>".into(),
            tab: "storage".into(),
            key: "fs:/".into(),
            ..Default::default()
        });
        let cfg = Config::default();
        let l = line(&s, &cfg);
        assert_ne!(l.text, cfg.bar.icon);
        assert_eq!(l.class, "act");
        assert!(l.tooltip.contains("96% full &amp; &lt;rising&gt;"));
    }

    #[test]
    fn each_level_has_its_own_glyph() {
        let mut cfg = Config::default();
        let b = &cfg.bar;
        let all = [
            Some(&b.icon),
            b.icon_heads_up.as_ref(),
            b.icon_act.as_ref(),
            b.icon_offline.as_ref(),
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(a.is_some() && !all[..i].contains(a));
        }
        cfg.bar.icon_act = Some("!".into());
        cfg.bar.icon_session = Some("R".into());
        let mut s = Snapshot::default();
        assert_eq!(line(&s, &cfg).text, cfg.bar.icon);
        s.session = Some(rh_core::model::Session::default());
        assert_eq!(line(&s, &cfg).text, "R");
        s.lamp.level = Level::Act;
        assert_eq!(line(&s, &cfg).text, "!");
        // An unset one falls back to the plain icon.
        cfg.bar.icon_heads_up = None;
        s.lamp.level = Level::HeadsUp;
        assert_eq!(line(&s, &cfg).text, cfg.bar.icon);
        cfg.bar.icon_offline = Some("x".into());
        assert_eq!(offline(&cfg).text, "x");
    }

    #[test]
    fn unwatched_subsystems_show_in_tooltip() {
        let mut s = Snapshot::default();
        s.lamp.unwatched = vec!["units".into(), "disks".into()];
        let l = line(&s, &Config::default());
        assert!(l.tooltip.contains("Not watched: units, disks"));
    }

    #[test]
    fn tooltip_sanitizes_control_characters_and_escapes() {
        let mut s = Snapshot::default();
        s.lamp.level = Level::Act;
        s.lamp.reasons.push(Reason {
            level: Level::Act,
            text: "bad\x1b[31m\nfake line".into(),
            tab: "network".into(),
            key: "remote:x".into(),
            ..Default::default()
        });
        let l = line(&s, &Config::default());
        assert!(!l.tooltip.contains('\x1b'));
        assert!(!l.tooltip.contains("\nfake line"));
        assert!(l.tooltip.contains("bad fake line"));

        let off = offline_with(&Config::default(), "stalled\x1b[2J\n<now>");
        assert!(!off.tooltip.contains('\x1b'));
        assert!(!off.tooltip.contains('\n'));
        assert_eq!(off.tooltip, "stalled &lt;now&gt;");
    }

    #[test]
    fn fleet_summary_reaches_tooltip_sanitized() {
        let mut s = Snapshot::default();
        s.remotes.push(rh_core::model::RemoteHost {
            name: "rime".into(),
            online: true,
            ever: true,
            level: Level::Calm,
            ..Default::default()
        });
        s.remotes.push(rh_core::model::RemoteHost {
            name: "hoarfrost\n<x>".into(),
            online: false,
            ever: true,
            ..Default::default()
        });
        let l = line(&s, &Config::default());
        assert!(
            l.tooltip
                .contains("Fleet: rime calm · hoarfrost &lt;x&gt; offline"),
            "{}",
            l.tooltip
        );
    }
}
