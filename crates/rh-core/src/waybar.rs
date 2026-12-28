//! Reads waybar's `config.jsonc`: where the bar is and where Roundhouse's
//! module sits on it, so the drawer opens from it under sway and niri.
//!
//! A small, forgiving parser: what it cannot read is left out.

use std::path::PathBuf;

/// What the drawer borrows from the bar's config.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BarLayout {
    pub position: Option<String>,
    pub height: Option<u32>,
    pub layer: Option<String>,
    /// Where the module that runs `rh bar` sits along the bar: 0 in
    /// `modules-left`, 0.5 in `modules-center`, 1 in `modules-right`.
    pub along: Option<f64>,
    /// How the config runs `rh bar`, whether or not a bar shows the module.
    pub exec: Option<String>,
}

impl BarLayout {
    /// What `bar_anchor` needs to open the drawer from this bar under a
    /// compositor that cannot say where the cursor is (sway, niri).
    pub fn hint(&self) -> bar_anchor::BarHint {
        let edge = match self.position.as_deref() {
            Some("bottom") => bar_anchor::Edge::Bottom,
            Some("left") => bar_anchor::Edge::Left,
            Some("right") => bar_anchor::Edge::Right,
            // Waybar's default.
            _ => bar_anchor::Edge::Top,
        };
        bar_anchor::BarHint {
            edge: Some(edge),
            size: self.height.map(f64::from),
            along: self.along,
        }
    }
}

/// `config.jsonc`, then `config`, as waybar looks for them.
pub fn config_path() -> Option<PathBuf> {
    let dir = crate::paths::waybar_dir();
    ["config.jsonc", "config"]
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.exists())
}

pub fn load_layout() -> Option<BarLayout> {
    std::fs::read_to_string(config_path()?)
        .ok()
        .map(|t| parse_config(&t))
}

use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::fmt;

/// Removes `//` and `/* */` comments and trailing commas, leaving strings
/// alone, so serde_json can read waybar's JSONC.
pub fn strip_jsonc(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let mut span = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
        } else if c == b'"' {
            in_str = true;
            i += 1;
        } else if c == b'/' && b.get(i + 1) == Some(&b'/') {
            out.extend_from_slice(&b[span..i]);
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            span = i;
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            out.extend_from_slice(&b[span..i]);
            i += 2;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i = (i + 2).min(b.len());
            span = i;
        } else if c == b'}' || c == b']' {
            out.extend_from_slice(&b[span..i]);
            // Walk back over whitespace and remove a trailing comma.
            let mut end = out.len();
            while end > 0 && out[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            if end > 0 && out[end - 1] == b',' {
                out.remove(end - 1);
            }
            out.push(c);
            i += 1;
            span = i;
        } else {
            i += 1;
        }
    }
    out.extend_from_slice(&b[span..]);
    // SAFETY: input is valid UTF-8 and we only ever drop ASCII comment bytes
    // and ASCII commas outside strings.
    String::from_utf8(out).unwrap_or_default()
}

struct LenientString(Option<String>);

impl<'de> Deserialize<'de> for LenientString {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LenientString;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any json value")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LenientString(Some(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(LenientString(Some(v)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientString(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientString(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientString(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientString(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientString(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(LenientString(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientString(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientString(None))
            }
        }
        d.deserialize_any(V)
    }
}

struct LenientU32(Option<u32>);

impl<'de> Deserialize<'de> for LenientU32 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LenientU32;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any json value")
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(LenientU32(Some(v as u32)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(LenientU32(u32::try_from(v).ok()))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientU32(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientU32(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientU32(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientU32(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(LenientU32(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientU32(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientU32(None))
            }
        }
        d.deserialize_any(V)
    }
}

struct LenientStringVec(Option<Vec<String>>);

impl<'de> Deserialize<'de> for LenientStringVec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LenientStringVec;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any json value")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(LenientString(item)) = seq.next_element::<LenientString>()? {
                    if let Some(s) = item {
                        out.push(s);
                    }
                }
                Ok(LenientStringVec(Some(out)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientStringVec(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientStringVec(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientStringVec(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientStringVec(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientStringVec(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientStringVec(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(LenientStringVec(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientStringVec(None))
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Default)]
struct RawModule {
    exec: Option<String>,
    modules: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for RawModule {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ModVisitor;
        impl<'de> Visitor<'de> for ModVisitor {
            type Value = RawModule;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a waybar module value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawModule, A::Error> {
                let mut m = RawModule::default();
                while let Some(k) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match k.as_ref() {
                        "exec" => m.exec = map.next_value::<LenientString>()?.0,
                        "modules" => m.modules = map.next_value::<LenientStringVec>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(m)
            }
            fn visit_bool<E>(self, _: bool) -> Result<RawModule, E> {
                Ok(RawModule::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<RawModule, E> {
                Ok(RawModule::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<RawModule, E> {
                Ok(RawModule::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<RawModule, E> {
                Ok(RawModule::default())
            }
            fn visit_str<E>(self, _: &str) -> Result<RawModule, E> {
                Ok(RawModule::default())
            }
            fn visit_unit<E>(self) -> Result<RawModule, E> {
                Ok(RawModule::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<RawModule, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawModule::default())
            }
        }
        d.deserialize_any(ModVisitor)
    }
}

#[derive(Default)]
struct RawBar {
    position: Option<String>,
    height: Option<u32>,
    layer: Option<String>,
    left: Vec<String>,
    center: Vec<String>,
    right: Vec<String>,
    modules: Vec<(String, RawModule)>,
}

impl<'de> Deserialize<'de> for RawBar {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct BarVisitor;
        impl<'de> Visitor<'de> for BarVisitor {
            type Value = RawBar;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a waybar bar object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawBar, A::Error> {
                let mut b = RawBar::default();
                while let Some(k) = map.next_key::<String>()? {
                    match k.as_str() {
                        "position" => {
                            b.position = map.next_value::<LenientString>()?.0;
                        }
                        "height" => {
                            b.height = map.next_value::<LenientU32>()?.0;
                        }
                        "layer" => {
                            b.layer = map.next_value::<LenientString>()?.0;
                        }
                        "modules-left" => {
                            b.left = map.next_value::<LenientStringVec>()?.0.unwrap_or_default();
                        }
                        "modules-center" => {
                            b.center = map.next_value::<LenientStringVec>()?.0.unwrap_or_default();
                        }
                        "modules-right" => {
                            b.right = map.next_value::<LenientStringVec>()?.0.unwrap_or_default();
                        }
                        _ => {
                            let m = map.next_value::<RawModule>()?;
                            if m.exec.is_some() || m.modules.is_some() {
                                b.modules.push((k, m));
                            }
                        }
                    }
                }
                b.modules.sort_by(|a, b| a.0.cmp(&b.0));
                Ok(b)
            }
        }
        d.deserialize_map(BarVisitor)
    }
}

struct LenientRawBar(Option<RawBar>);

impl<'de> Deserialize<'de> for LenientRawBar {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LenientRawBar;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any json value")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RawBar::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|b| LenientRawBar(Some(b)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientRawBar(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientRawBar(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientRawBar(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientRawBar(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientRawBar(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientRawBar(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(LenientRawBar(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientRawBar(None))
            }
        }
        d.deserialize_any(V)
    }
}

struct RawConfig(Vec<RawBar>);

impl<'de> Deserialize<'de> for RawConfig {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct CfgVisitor;
        impl<'de> Visitor<'de> for CfgVisitor {
            type Value = RawConfig;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a waybar config object or array")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<RawConfig, A::Error> {
                let mut out = Vec::new();
                while let Some(LenientRawBar(b)) = seq.next_element::<LenientRawBar>()? {
                    if let Some(b) = b {
                        out.push(b);
                    }
                }
                Ok(RawConfig(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<RawConfig, A::Error> {
                let b = RawBar::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(RawConfig(vec![b]))
            }
        }
        d.deserialize_any(CfgVisitor)
    }
}

pub fn parse_config(text: &str) -> BarLayout {
    let stripped = strip_jsonc(text);
    let Ok(RawConfig(bars)) = serde_json::from_str::<RawConfig>(&stripped) else {
        return BarLayout::default();
    };
    let exec = bars
        .iter()
        .flat_map(|b| b.modules.iter().map(|(_, m)| m))
        .find(|m| runs_our_bar(m))
        .and_then(|m| m.exec.clone());
    let found = bars
        .iter()
        .find_map(|b| module_along(b).map(|along| (b, along)));
    let (bar, along) = match found {
        Some((b, along)) => (Some(b), Some(along)),
        None => (bars.first(), None),
    };
    BarLayout {
        position: bar.and_then(|b| b.position.clone()),
        height: bar.and_then(|b| b.height),
        layer: bar.and_then(|b| b.layer.clone()),
        along,
        exec,
    }
}

/// Where in `bar` the module that runs `rh bar` sits, by the list that
/// names it (directly or inside a `group/`).
fn module_along(bar: &RawBar) -> Option<f64> {
    [(&bar.left, 0.0), (&bar.center, 0.5), (&bar.right, 1.0)]
        .into_iter()
        .find(|(list, _)| names_our_module(bar, list, 0))
        .map(|(_, along)| along)
}

fn names_our_module(bar: &RawBar, list: &[String], depth: u8) -> bool {
    list.iter().any(|name| {
        let Some((_, module)) = bar.modules.iter().find(|(k, _)| k == name) else {
            return false;
        };
        runs_our_bar(module)
            || (depth < 4
                && name.starts_with("group/")
                && module
                    .modules
                    .as_deref()
                    .is_some_and(|sub| names_our_module(bar, sub, depth + 1)))
    })
}

/// The module's `exec` is `rh bar`, by any path.
fn runs_our_bar(module: &RawModule) -> bool {
    let exec = module.exec.as_deref().unwrap_or_default();
    let mut words = exec.split_whitespace();
    let program = words.next().unwrap_or_default();
    let program = program.rsplit('/').next().unwrap_or_default();
    program == "rh" && words.next() == Some("bar")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_module_no_bar_lists_is_still_found() {
        let l = parse_config(
            r#"{"modules-right": ["clock"], "custom/roundhouse": {"exec": "~/.local/bin/rh bar"}}"#,
        );
        assert_eq!(l.along, None);
        assert_eq!(l.exec.as_deref(), Some("~/.local/bin/rh bar"));
        assert_eq!(parse_config(r#"{"modules-right": ["clock"]}"#).exec, None);
    }

    #[test]
    fn jsonc_config() {
        let cfg = r#"{
  // the bar
  "layer": "top",
  "position": "bottom", /* where */
  "height": 24,
  "format": "{icon} // not a comment °C 󰓅",
  "modules-right": ["cpu", "memory",],
}"#;
        let l = parse_config(cfg);
        assert_eq!(l.position.as_deref(), Some("bottom"));
        assert_eq!(l.height, Some(24));
        assert_eq!(l.layer.as_deref(), Some("top"));
        assert!(strip_jsonc(cfg).contains("// not a comment °C 󰓅"));
    }

    #[test]
    fn list_of_bars() {
        let l = parse_config(r#"[{"position":"left"},{"position":"top"}]"#);
        assert_eq!(l.position.as_deref(), Some("left"));
        assert_eq!(l.along, None);
    }

    #[test]
    fn finds_our_module_and_its_bar() {
        let cfg = r#"[
  {"position": "left", "modules-left": ["clock"], "clock": {}},
  {
    "position": "bottom",
    "height": 26,
    "modules-left": ["custom/other"],
    "modules-right": ["cpu", "group/media"],
    "group/media": {"modules": ["image#art", "custom/ours"]},
    "custom/other": {"exec": "other bar"},
    "custom/ours": {"exec": "~/.local/bin/rh bar", "return-type": "json"}
  }
]"#;
        let l = parse_config(cfg);
        assert_eq!(l.position.as_deref(), Some("bottom"));
        assert_eq!(l.along, Some(1.0));
        let h = l.hint();
        assert_eq!(h.edge, Some(bar_anchor::Edge::Bottom));
        assert_eq!(h.size, Some(26.0));
        assert_eq!(h.along, Some(1.0));
        let center = parse_config(
            r#"{"modules-center": ["custom/x"], "custom/x": {"exec": "rh bar --verbose"}}"#,
        );
        assert_eq!(center.along, Some(0.5));
        assert_eq!(center.hint().edge, Some(bar_anchor::Edge::Top));
        let lookalike =
            parse_config(r#"{"modules-left": ["custom/x"], "custom/x": {"exec": "notrh bar"}}"#);
        assert_eq!(lookalike.along, None);
    }

    #[test]
    fn tolerates_wrong_typed_fields() {
        let cfg = r#"{
            "position": "bottom",
            "height": 24.0,
            "layer": {"bad": true},
            "modules-left": [1, "custom/rh"],
            "modules-center": null,
            "modules-right": "clock",
            "custom/bad": {"exec": ["not", "a", "string"], "modules": {"x": 1}},
            "custom/rh": {"exec": "rh bar"}
        }"#;
        let l = parse_config(cfg);
        assert_eq!(l.position.as_deref(), Some("bottom"));
        assert_eq!(l.height, None);
        assert_eq!(l.layer, None);
        assert_eq!(l.along, Some(0.0));
        assert_eq!(l.exec.as_deref(), Some("rh bar"));

        let arr = parse_config(r#"[123, null, {"position": "top", "height": 30}]"#);
        assert_eq!(arr.position.as_deref(), Some("top"));
        assert_eq!(arr.height, Some(30));
    }
}
