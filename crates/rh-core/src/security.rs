//! Which pending updates fix a security bug, and which of those bugs
//! attackers are known to use. Two lists say so: Debian's security tracker
//! (which version fixed each bug, and whether Debian thinks it matters) and
//! CISA's known exploited vulnerabilities. Arch publishes too little to go
//! on. `rh updates check` downloads both; this module only compares.

use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read;

/// One bug Debian fixed in a package.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Advisory {
    pub cve: String,
    /// The upstream version that fixed it.
    pub fixed: String,
    /// Debian marks it `unimportant`: not a bug in the package as shipped.
    pub unimportant: bool,
    /// Debian fixed it in a later package revision (`-2`, `-3`, ...), so
    /// the upstream version alone may not carry the fix.
    pub backport: bool,
}

/// A bug attackers are known to use (CISA's list).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Exploited {
    pub cve: String,
    /// When CISA listed it, `YYYY-MM-DD`.
    pub added: String,
    /// CISA's name for it.
    pub what: String,
}

/// What a pending update fixes, by Debian's account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Fixes {
    /// The Arch package.
    pub name: String,
    /// The installed and pending versions that were assessed.
    pub old: String,
    pub new: String,
    /// How many bugs it fixes.
    pub fixes: usize,
    /// The fixed bugs attackers use, less those Debian marks `unimportant`.
    pub exploited: Vec<Exploited>,
    /// Debian unstable's upstream version when the pending update is ahead
    /// of it, so newer fixes cannot be seen yet.
    pub debian_behind: Option<String>,
    /// Exploited bugs Debian fixed only in a backport revision, where the
    /// upstream fix version is unknown.
    pub uncertain: Vec<Exploited>,
}

/// What the last check learned about security (part of `updates.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Checked {
    /// Unix seconds when both lists were last read; 0 for never.
    pub at: f64,
    /// Pending updates Debian knows, with what they fix. Rebuilds are left
    /// out: the version they ship does not move.
    pub packages: Vec<Fixes>,
    /// Pending updates that change version but Debian has no data for.
    pub unknown: Vec<String>,
    /// The `(old, new)` versions recorded for each entry in `unknown`.
    pub unknown_versions: HashMap<String, (String, String)>,
    /// Pending updates that change version and were not covered by the last
    /// matching security check (for example after a failed security refresh).
    pub unchecked: Vec<String>,
    /// File signature `(mtime_secs, len)` of `debian-security.json.gz` last assessed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deb_sig: Option<(u64, u64)>,
    /// File signature `(mtime_secs, len)` of `kev.json` last assessed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kev_sig: Option<(u64, u64)>,
    /// Version of `rh` whose `assess` logic produced this result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assessed_by: Option<String>,
}

const DIST_MARKS: &[&str] = &[
    ".arch", "+arch", "~arch", ".dfsg", "+dfsg", "~dfsg", ".ds", "+ds", "~ds", ".git", "+git",
    "~git", ".deb", "+deb", "~deb",
];

/// Zero-alloc variant of [`upstream`] when no `.p` patch rewrite is needed.
pub fn upstream_cow(v: &str) -> Cow<'_, str> {
    let mut v = crate::updates::upstream(v);
    // Debian marks a reverted upstream with `+really` (e.g.
    // `5.6.1+really5.4.5-1`, `2.0207+dfsg+really+2.0134-8`): keep the part
    // after the last `really`.
    let bytes = v.as_bytes();
    if let Some(pos) = v.rmatch_indices("really").find_map(|(i, _)| {
        (i > 0 && matches!(bytes[i - 1], b'.' | b'+' | b'~')).then_some(i + "really".len())
    }) {
        v = v[pos..].trim_start_matches(['.', '+', '~', '-']);
    }
    let mut end = v.len();
    for mark in DIST_MARKS {
        if let Some(i) = v.find(mark) {
            end = end.min(i);
        }
    }
    let v = &v[..end];
    // Arch writes patch releases as `1.9.17.p2`; Debian writes `1.9.17p2`.
    let vb = v.as_bytes();
    let has_dot_p = (1..vb.len().saturating_sub(2)).any(|i| {
        vb[i] == b'.'
            && vb[i - 1].is_ascii_digit()
            && vb[i + 1] == b'p'
            && vb[i + 2].is_ascii_digit()
    });
    if !has_dot_p {
        return Cow::Borrowed(v);
    }
    let mut out = Vec::with_capacity(vb.len());
    for i in 0..vb.len() {
        if vb[i] == b'.'
            && i > 0
            && i + 2 < vb.len()
            && vb[i - 1].is_ascii_digit()
            && vb[i + 1] == b'p'
            && vb[i + 2].is_ascii_digit()
        {
            continue;
        }
        out.push(vb[i]);
    }
    Cow::Owned(String::from_utf8(out).unwrap_or_else(|_| v.to_string()))
}

/// The version without epoch, package release or a distribution's marks
/// ("1:9.6p1-1" is "9.6p1", "2.4+dfsg-3" is "2.4", "7.3.9.arch1-1" is
/// "7.3.9", "5.6.1+really5.4.5-1" is "5.4.5", "1.9.17.p2-1" is "1.9.17p2").
pub fn upstream(v: &str) -> String {
    upstream_cow(v).into_owned()
}

/// Whether a Debian `fixed_version` patched an older upstream version in a
/// later Debian revision (`-2`, `-3`, ...) rather than shipping an upstream fix.
pub fn is_debian_backport(raw_fixed: &str) -> bool {
    let Some((_, rev)) = raw_fixed.rsplit_once('-') else {
        return false;
    };
    !(rev == "1" || rev == "0.1" || rev.starts_with("1~") || rev.starts_with("0~"))
}

/// Known upstream fix versions for exploited bugs where Debian's tracker
/// records an earlier backported revision instead.
const UPSTREAM_FIXES: &[(&str, &str, &str)] = &[("sudo", "CVE-2025-32463", "1.9.17p1")];

/// Compares versions the way pacman's `vercmp` (libalpm's rpmvercmp) does:
/// runs of digits as numbers, runs of letters as text, a number newer than
/// letters, and leftover letters older than nothing.
pub fn vercmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let at = |s: &[u8], i: usize| s.get(i).copied().unwrap_or(0);
    let (mut one, mut two) = (0, 0);
    let (mut p1, mut p2) = (0, 0);
    while at(a, one) != 0 && at(b, two) != 0 {
        while at(a, one) != 0 && !at(a, one).is_ascii_alphanumeric() {
            one += 1;
        }
        while at(b, two) != 0 && !at(b, two).is_ascii_alphanumeric() {
            two += 1;
        }
        if at(a, one) == 0 || at(b, two) == 0 {
            break;
        }
        if one - p1 != two - p2 {
            return (one - p1).cmp(&(two - p2));
        }
        p1 = one;
        p2 = two;
        let num = at(a, p1).is_ascii_digit();
        let kind = |c: u8| {
            if num {
                c.is_ascii_digit()
            } else {
                c.is_ascii_alphabetic()
            }
        };
        while at(a, p1) != 0 && kind(at(a, p1)) {
            p1 += 1;
        }
        while at(b, p2) != 0 && kind(at(b, p2)) {
            p2 += 1;
        }
        if p2 == two {
            return if num {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let (mut x, mut y) = (&a[one..p1], &b[two..p2]);
        if num {
            while x.first() == Some(&b'0') {
                x = &x[1..];
            }
            while y.first() == Some(&b'0') {
                y = &y[1..];
            }
            let o = x.len().cmp(&y.len());
            if o != Ordering::Equal {
                return o;
            }
        }
        let o = x.cmp(y);
        if o != Ordering::Equal {
            return o;
        }
        one = p1;
        two = p2;
    }
    let (c1, c2) = (at(a, one), at(b, two));
    if c1 == 0 && c2 == 0 {
        return Ordering::Equal;
    }
    if (c1 == 0 && !c2.is_ascii_alphabetic()) || c1.is_ascii_alphabetic() {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn static_debian_name(arch: &str) -> Option<&'static str> {
    match arch {
        "linux" | "linux-zen" | "linux-hardened" | "linux-rt" => Some("linux"),
        "linux-firmware" => Some("firmware-nonfree"),
        "google-chrome" | "chromium" => Some("chromium"),
        "firefox" => Some("firefox"),
        "thunderbird" => Some("thunderbird"),
        "xorg-xwayland" => Some("xwayland"),
        "xorg-server" | "xorg-server-common" | "xorg-server-xvfb" | "xorg-server-xephyr" => {
            Some("xorg-server")
        }
        "nvidia-open" | "nvidia-open-dkms" => Some("nvidia-open-gpu-kernel-modules"),
        "nvidia-utils" => Some("nvidia-graphics-drivers"),
        "gnutls" => Some("gnutls28"),
        "xz" => Some("xz-utils"),
        "sqlite" => Some("sqlite3"),
        "libpng" => Some("libpng1.6"),
        "libtiff" => Some("tiff"),
        "rust" => Some("rustc"),
        "docker" => Some("docker.io"),
        "qt5-base" => Some("qtbase-opensource-src"),
        "qt6-webengine" => Some("qt6-webengine"),
        "webkit2gtk" | "webkit2gtk-4.1" | "webkitgtk-6.0" => Some("webkit2gtk"),
        "libxml2" => Some("libxml2"),
        "lib32-glibc" => Some("glibc"),
        "lib32-openssl" => Some("openssl"),
        "lib32-curl" | "libcurl-gnutls" => Some("curl"),
        "python-pip" => Some("python-pip"),
        "python-jinja" => Some("jinja2"),
        "python-requests" => Some("requests"),
        "python-urllib3" => Some("python-urllib3"),
        "python-cryptography" => Some("python-cryptography"),
        "python-setuptools" => Some("setuptools"),
        "python-pillow" => Some("pillow"),
        "vim-runtime" | "gvim" => Some("vim"),
        "wireshark-cli" | "wireshark-qt" => Some("wireshark"),
        "libreoffice-fresh" => Some("libreoffice"),
        "gst-plugins-base" | "gst-plugins-base-libs" => Some("gst-plugins-base1.0"),
        "gst-plugins-good" => Some("gst-plugins-good1.0"),
        "gst-plugins-bad" | "gst-plugins-bad-libs" => Some("gst-plugins-bad1.0"),
        "gst-plugins-ugly" => Some("gst-plugins-ugly1.0"),
        "gstreamer" => Some("gstreamer1.0"),
        "libssh2" => Some("libssh2"),
        "openssh" => Some("openssh"),
        "gnupg" => Some("gnupg2"),
        "bind" => Some("bind9"),
        "libcap" => Some("libcap2"),
        "polkit" => Some("policykit-1"),
        "procps-ng" => Some("procps"),
        "perl" => Some("perl"),
        "binutils" => Some("binutils"),
        "cups" => Some("cups"),
        "cups-filters" => Some("cups-filters"),
        "imagemagick" => Some("imagemagick"),
        "ghostscript" => Some("ghostscript"),
        "poppler" | "poppler-glib" => Some("poppler"),
        "nss" => Some("nss"),
        "libjpeg-turbo" => Some("libjpeg-turbo"),
        "freetype2" => Some("freetype"),
        "harfbuzz" => Some("harfbuzz"),
        "expat" => Some("expat"),
        "zlib" => Some("zlib"),
        "bzip2" => Some("bzip2"),
        "pam" => Some("pam"),
        "shadow" => Some("shadow"),
        "util-linux" | "util-linux-libs" => Some("util-linux"),
        "systemd-libs" => Some("systemd"),
        "glib2" => Some("glib2.0"),
        "gtk3" => Some("gtk+3.0"),
        "gtk4" => Some("gtk4"),
        "dbus" => Some("dbus"),
        "libx11" => Some("libx11"),
        "libxpm" => Some("libxpm"),
        "mesa" => Some("mesa"),
        "pipewire" => Some("pipewire"),
        "ffmpeg" => Some("ffmpeg"),
        "libvpx" => Some("libvpx"),
        "libwebp" => Some("libwebp"),
        "libarchive" => Some("libarchive"),
        "libgcrypt" => Some("libgcrypt20"),
        "krb5" => Some("krb5"),
        "unzip" => Some("unzip"),
        "tar" => Some("tar"),
        "less" => Some("less"),
        _ => None,
    }
}

/// Zero-alloc variant of [`debian_name`].
pub fn debian_name_cow<'a>(arch: &'a str, version: &str) -> Cow<'a, str> {
    if let Some(d) = static_debian_name(arch) {
        return Cow::Borrowed(d);
    }
    if arch == "python" {
        let up = upstream_cow(version);
        let mut parts = up.split('.');
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            return Cow::Owned(format!("python{a}.{b}"));
        }
    }
    if arch == "go" {
        let up = upstream_cow(version);
        let mut parts = up.split('.');
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            return Cow::Owned(format!("golang-{a}.{b}"));
        }
    }
    Cow::Borrowed(arch)
}

/// Debian's name for an Arch package: from the table, Python's and Go's own by
/// their version ("python" 3.13.1 is "python3.13", "go" 2:1.26.2-1 is
/// "golang-1.26"), else the same name.
pub fn debian_name(arch: &str, version: &str) -> String {
    debian_name_cow(arch, version).into_owned()
}

fn vercmp_bytes(a: &[u8], b: &[u8]) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let at = |s: &[u8], i: usize| s.get(i).copied().unwrap_or(0);
    let (mut one, mut two) = (0, 0);
    let (mut p1, mut p2) = (0, 0);
    while at(a, one) != 0 && at(b, two) != 0 {
        while at(a, one) != 0 && !at(a, one).is_ascii_alphanumeric() {
            one += 1;
        }
        while at(b, two) != 0 && !at(b, two).is_ascii_alphanumeric() {
            two += 1;
        }
        if at(a, one) == 0 || at(b, two) == 0 {
            break;
        }
        if one - p1 != two - p2 {
            return (one - p1).cmp(&(two - p2));
        }
        p1 = one;
        p2 = two;
        let num = at(a, p1).is_ascii_digit();
        let kind = |c: u8| {
            if num {
                c.is_ascii_digit()
            } else {
                c.is_ascii_alphabetic()
            }
        };
        while at(a, p1) != 0 && kind(at(a, p1)) {
            p1 += 1;
        }
        while at(b, p2) != 0 && kind(at(b, p2)) {
            p2 += 1;
        }
        if p2 == two {
            return if num {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let (mut x, mut y) = (&a[one..p1], &b[two..p2]);
        if num {
            while x.first() == Some(&b'0') {
                x = &x[1..];
            }
            while y.first() == Some(&b'0') {
                y = &y[1..];
            }
            let o = x.len().cmp(&y.len());
            if o != Ordering::Equal {
                return o;
            }
        }
        let o = x.cmp(y);
        if o != Ordering::Equal {
            return o;
        }
        one = p1;
        two = p2;
    }
    let (c1, c2) = (at(a, one), at(b, two));
    if c1 == 0 && c2 == 0 {
        return Ordering::Equal;
    }
    if (c1 == 0 && !c2.is_ascii_alphabetic()) || c1.is_ascii_alphabetic() {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

/// Inserts `.` before `p` in `digit 'p' digit` runs using a stack buffer when
/// possible, matching the exact comparison key of `cmp_upstream`.
fn with_patch_key<R>(v: &str, f: impl FnOnce(&[u8]) -> R) -> R {
    let vb = v.as_bytes();
    let extra = (1..vb.len().saturating_sub(1))
        .filter(|&i| vb[i] == b'p' && vb[i - 1].is_ascii_digit() && vb[i + 1].is_ascii_digit())
        .count();
    if extra == 0 {
        return f(vb);
    }
    if vb.len() + extra <= 64 {
        let mut stack = [0u8; 64];
        let mut w = 0;
        for i in 0..vb.len() {
            if vb[i] == b'p'
                && i > 0
                && i + 1 < vb.len()
                && vb[i - 1].is_ascii_digit()
                && vb[i + 1].is_ascii_digit()
            {
                stack[w] = b'.';
                w += 1;
            }
            stack[w] = vb[i];
            w += 1;
        }
        f(&stack[..w])
    } else {
        let mut out = Vec::with_capacity(vb.len() + extra);
        for i in 0..vb.len() {
            if vb[i] == b'p'
                && i > 0
                && i + 1 < vb.len()
                && vb[i - 1].is_ascii_digit()
                && vb[i + 1].is_ascii_digit()
            {
                out.push(b'.');
            }
            out.push(vb[i]);
        }
        f(&out)
    }
}

/// Compares normalized upstream versions like `vercmp`, treating patch
/// releases such as `1.9.17p1` as newer than `1.9.17` (rpmvercmp treats bare
/// trailing letters as prerelease) and Debian `~` prereleases (`8.21.0~rc2`)
/// as older than their final release (`8.21.0`).
fn cmp_upstream(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (mut ia, mut ib) = (a.split('~'), b.split('~'));
    loop {
        match (ia.next(), ib.next()) {
            (Some(x), Some(y)) => {
                let o = with_patch_key(x, |xb| with_patch_key(y, |yb| vercmp_bytes(xb, yb)));
                if o != Ordering::Equal {
                    return o;
                }
            }
            // In Debian, `~` sorts before end of string: `8.21.0~rc2 < 8.21.0`.
            (Some(_), None) => return Ordering::Less,
            (None, Some(_)) => return Ordering::Greater,
            (None, None) => return Ordering::Equal,
        }
    }
}

fn leading_num(seg: &str) -> Option<u64> {
    let end = seg.find(|c: char| !c.is_ascii_digit()).unwrap_or(seg.len());
    seg[..end].parse().ok()
}

/// Whether `old` is still at or within one minor step of a Debian backport's
/// base upstream version, so ancient backports do not keep firing when Arch
/// lags `sid`.
fn near_base(old: &str, base: &str) -> bool {
    if cmp_upstream(old, base) != Ordering::Greater {
        return true;
    }
    let mm = |v: &str| {
        let mut it = v.split('.');
        let maj = leading_num(it.next()?)?;
        let min = it.next().and_then(leading_num).unwrap_or(0);
        Some((maj, min))
    };
    matches!(
        (mm(old), mm(base)),
        (Some((om, on)), Some((bm, bn))) if om == bm && on <= bn.saturating_add(1)
    )
}

/// The bugs an update from `old` to `new` fixes: Debian fixed each in a
/// non-backport version newer than `old` and no newer than `new`.
pub fn fixed_by<'a>(old: &str, new: &str, advisories: &'a [Advisory]) -> Vec<&'a Advisory> {
    let (old, new) = (upstream(old), upstream(new));
    if old == new {
        return vec![];
    }
    advisories
        .iter()
        .filter(|a| {
            !a.backport
                && cmp_upstream(&old, &a.fixed) == Ordering::Less
                && cmp_upstream(&a.fixed, &new) != Ordering::Greater
        })
        .collect()
}

/// What one pending update fixes, and which of those bugs are exploited.
pub fn assess(
    name: &str,
    old: &str,
    new: &str,
    advisories: &[Advisory],
    sid: Option<&str>,
    kev: &HashMap<String, Exploited>,
) -> Fixes {
    let old_up = upstream_cow(old);
    let new_up = upstream_cow(new);
    let debian_behind = sid
        .filter(|s| cmp_upstream(&new_up, s) == Ordering::Greater)
        .map(String::from);
    let mut fixes = 0usize;
    let mut exploited = Vec::new();
    let mut uncertain = Vec::new();
    if old_up != new_up {
        let old_below_sid = sid.is_none_or(|s| cmp_upstream(&old_up, s) == Ordering::Less);
        for a in advisories {
            if a.backport {
                if !a.unimportant {
                    if let Some(ex) = kev.get(&a.cve) {
                        if cmp_upstream(&new_up, &a.fixed) == Ordering::Greater
                            && (old_below_sid
                                || sid
                                    .is_some_and(|s| cmp_upstream(s, &a.fixed) == Ordering::Equal))
                            && near_base(&old_up, &a.fixed)
                        {
                            uncertain.push(ex.clone());
                        }
                    }
                }
            } else if cmp_upstream(&old_up, &a.fixed) == Ordering::Less
                && cmp_upstream(&a.fixed, &new_up) != Ordering::Greater
            {
                fixes += 1;
                if !a.unimportant {
                    if let Some(ex) = kev.get(&a.cve) {
                        exploited.push(ex.clone());
                    }
                }
            }
        }
    }
    Fixes {
        name: name.to_string(),
        old: old.to_string(),
        new: new.to_string(),
        fixes,
        exploited,
        debian_behind,
        uncertain,
    }
}

/// Debian unstable's current upstream version for a source package, from
/// `releases.sid.repositories.sid`.
pub fn sid_version(package: &serde_json::Value) -> Option<String> {
    let map = package.as_object()?;
    for entry in map.values() {
        let Some(v) = entry
            .get("releases")
            .and_then(|r| r.get("sid"))
            .and_then(|s| s.get("repositories"))
            .and_then(|r| r.get("sid"))
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        return Some(upstream(v));
    }
    None
}

/// Debian's tracker entries for one source package
/// (`{"CVE-...": {"releases": {"sid": {...}}}}`), as advisories: the bugs
/// unstable has resolved, with the version that did. Applies known upstream
/// overrides from `UPSTREAM_FIXES` when Debian records a backport instead.
pub fn advisories_for(debian_pkg: &str, package: &serde_json::Value) -> Vec<Advisory> {
    let Some(map) = package.as_object() else {
        return vec![];
    };
    map.iter()
        .filter_map(|(cve, entry)| {
            let sid = entry.get("releases")?.get("sid")?;
            if sid.get("status")?.as_str()? != "resolved" {
                return None;
            }
            let raw_fixed = sid.get("fixed_version")?.as_str()?;
            // "0": never affected.
            if raw_fixed == "0" {
                return None;
            }
            let (fixed, backport) = match UPSTREAM_FIXES
                .iter()
                .find(|(p, c, _)| *p == debian_pkg && *c == cve.as_str())
            {
                Some((_, _, v)) => ((*v).to_string(), false),
                None => (upstream(raw_fixed), is_debian_backport(raw_fixed)),
            };
            Some(Advisory {
                cve: cve.clone(),
                fixed,
                unimportant: sid.get("urgency").and_then(|u| u.as_str()) == Some("unimportant"),
                backport,
            })
        })
        .collect()
}

pub fn advisories(package: &serde_json::Value) -> Vec<Advisory> {
    advisories_for("", package)
}

/// Lenient string deserializer that yields `None` on `null` or unexpected JSON
/// types while consuming the full value so the stream stays synchronized.
#[derive(Default)]
struct LenientOptString(Option<String>);

impl<'de> Deserialize<'de> for LenientOptString {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LenientOptString;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any json value")
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LenientOptString(Some(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(LenientOptString(Some(v)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientOptString(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientOptString(None))
            }
        }
        d.deserialize_any(V)
    }
}

struct LenientKevEntry(Option<KevEntry>);

impl<'de> Deserialize<'de> for LenientKevEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LenientKevEntry;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any json value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut cve_id = LenientOptString::default();
                let mut date_added = LenientOptString::default();
                let mut vulnerability_name = LenientOptString::default();
                while let Some(k) = map.next_key::<Cow<'de, str>>()? {
                    match k.as_ref() {
                        "cveID" => cve_id = map.next_value::<LenientOptString>()?,
                        "dateAdded" => date_added = map.next_value::<LenientOptString>()?,
                        "vulnerabilityName" => {
                            vulnerability_name = map.next_value::<LenientOptString>()?
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LenientKevEntry(Some(KevEntry {
                    cve_id,
                    date_added,
                    vulnerability_name,
                })))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientKevEntry(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientKevEntry(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientKevEntry(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientKevEntry(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientKevEntry(None))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientKevEntry(None))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(LenientKevEntry(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientKevEntry(None))
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Default)]
struct LenientKevList(Vec<KevEntry>);

impl<'de> Deserialize<'de> for LenientKevList {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LenientKevList;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("array of vulnerabilities")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(LenientKevEntry(item)) = seq.next_element::<LenientKevEntry>()? {
                    if let Some(e) = item {
                        out.push(e);
                    }
                }
                Ok(LenientKevList(out))
            }
        }
        d.deserialize_seq(V)
    }
}

#[derive(Deserialize)]
struct KevDoc {
    vulnerabilities: LenientKevList,
}

struct KevEntry {
    cve_id: LenientOptString,
    date_added: LenientOptString,
    vulnerability_name: LenientOptString,
}

fn kev_from_doc(doc: KevDoc) -> Option<HashMap<String, Exploited>> {
    let mut out = HashMap::with_capacity(doc.vulnerabilities.0.len());
    for e in doc.vulnerabilities.0 {
        let cve_raw = e.cve_id.0.unwrap_or_default();
        let cve = crate::printable_cow(&cve_raw).into_owned();
        if !cve.starts_with("CVE-") {
            continue;
        }
        let added_raw = e.date_added.0.unwrap_or_default();
        let added = crate::printable_cow(&added_raw).into_owned();
        let name_raw = e.vulnerability_name.0.unwrap_or_default();
        let what_raw = crate::printable_cow(&name_raw);
        let what = crate::truncate_chars_str(&what_raw, 160).to_owned();
        out.insert(cve.clone(), Exploited { cve, added, what });
    }
    (!out.is_empty()).then_some(out)
}

/// Streaming reader variant of [`parse_kev`].
pub fn parse_kev_reader<R: Read>(r: R) -> Option<HashMap<String, Exploited>> {
    let doc: KevDoc = serde_json::from_reader(r).ok()?;
    kev_from_doc(doc)
}

/// CISA's catalog (`{"vulnerabilities": [{"cveID", "dateAdded", ...}]}`).
pub fn parse_kev(text: &str) -> Option<HashMap<String, Exploited>> {
    let doc: KevDoc = serde_json::from_str(text).ok()?;
    kev_from_doc(doc)
}

struct SidRepoSeed;
impl<'de> DeserializeSeed<'de> for SidRepoSeed {
    type Value = Option<String>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<String>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("repositories map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut sid = None;
                while let Some(k) = map.next_key::<Cow<'de, str>>()? {
                    if k == "sid" {
                        sid = map.next_value::<LenientOptString>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(sid)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Default)]
struct SidRelease {
    status: Option<String>,
    fixed_version: Option<String>,
    urgency: Option<String>,
    repo_sid: Option<String>,
}

struct SidReleaseSeed;
impl<'de> DeserializeSeed<'de> for SidReleaseSeed {
    type Value = Option<SidRelease>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<SidRelease>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("sid release object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = SidRelease::default();
                while let Some(k) = map.next_key::<Cow<'de, str>>()? {
                    match k.as_ref() {
                        "status" => out.status = map.next_value::<LenientOptString>()?.0,
                        "fixed_version" => {
                            out.fixed_version = map.next_value::<LenientOptString>()?.0
                        }
                        "urgency" => out.urgency = map.next_value::<LenientOptString>()?.0,
                        "repositories" => out.repo_sid = map.next_value_seed(SidRepoSeed)?,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(Some(out))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

struct ReleasesSeed;
impl<'de> DeserializeSeed<'de> for ReleasesSeed {
    type Value = Option<SidRelease>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<SidRelease>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("releases map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut sid = None;
                while let Some(k) = map.next_key::<Cow<'de, str>>()? {
                    if k == "sid" {
                        sid = map.next_value_seed(SidReleaseSeed)?;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(sid)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

struct CveEntrySeed;
impl<'de> DeserializeSeed<'de> for CveEntrySeed {
    type Value = Option<SidRelease>;
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<SidRelease>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("cve entry object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut sid = None;
                while let Some(k) = map.next_key::<Cow<'de, str>>()? {
                    if k == "releases" {
                        sid = map.next_value_seed(ReleasesSeed)?;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(sid)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
        }
        d.deserialize_any(V)
    }
}

/// Extracted Debian tracker data keyed by source package name.
pub type DebianPackages = HashMap<String, (Option<String>, Vec<Advisory>)>;

struct JsonScanner<R: Read> {
    reader: R,
    buf: Vec<u8>,
    pos: usize,
    end: usize,
    eof: bool,
}

impl<R: Read> JsonScanner<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buf: vec![0u8; 256 * 1024],
            pos: 0,
            end: 0,
            eof: false,
        }
    }

    fn err(msg: &str) -> serde_json::Error {
        serde::de::Error::custom(msg)
    }

    fn refill(&mut self) -> serde_json::Result<usize> {
        if self.eof {
            return Ok(0);
        }
        let rem = self.end - self.pos;
        if rem > 0 && self.pos > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
        }
        self.pos = 0;
        self.end = rem;
        if self.end == self.buf.len() {
            return Err(Self::err("json scanner buffer full"));
        }
        loop {
            match self.reader.read(&mut self.buf[self.end..]) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(0);
                }
                Ok(n) => {
                    self.end += n;
                    return Ok(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(serde_json::Error::io(e)),
            }
        }
    }

    fn ensure(&mut self) -> serde_json::Result<bool> {
        if self.pos < self.end {
            return Ok(true);
        }
        Ok(self.refill()? > 0)
    }

    fn skip_ws(&mut self) -> serde_json::Result<()> {
        loop {
            while self.pos < self.end && self.buf[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
            if self.pos < self.end || !self.ensure()? {
                return Ok(());
            }
        }
    }

    fn peek(&mut self) -> serde_json::Result<Option<u8>> {
        if !self.ensure()? {
            return Ok(None);
        }
        Ok(Some(self.buf[self.pos]))
    }

    fn next(&mut self) -> serde_json::Result<Option<u8>> {
        if !self.ensure()? {
            return Ok(None);
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Ok(Some(b))
    }

    /// Reads a JSON string (opening `"` must still be at cursor) into `out`,
    /// preserving surrounding quotes and raw escapes. Returns `true` if any `\`
    /// escape appeared inside the string.
    fn read_string(&mut self, out: &mut Vec<u8>) -> serde_json::Result<bool> {
        out.clear();
        if self.next()? != Some(b'"') {
            return Err(Self::err("expected string opening quote"));
        }
        out.push(b'"');
        let mut escaped = false;
        loop {
            if !self.ensure()? {
                return Err(Self::err("unterminated json string"));
            }
            let slice = &self.buf[self.pos..self.end];
            match memchr::memchr2(b'"', b'\\', slice) {
                Some(i) => {
                    if slice[i] == b'"' {
                        out.extend_from_slice(&slice[..=i]);
                        self.pos += i + 1;
                        return Ok(escaped);
                    }
                    escaped = true;
                    out.extend_from_slice(&slice[..=i]);
                    self.pos += i + 1;
                    let Some(next) = self.next()? else {
                        return Err(Self::err("unterminated escape in json string"));
                    };
                    out.push(next);
                }
                None => {
                    out.extend_from_slice(slice);
                    self.pos = self.end;
                }
            }
        }
    }

    /// Skips a JSON string whose opening `"` has already been consumed.
    fn skip_string_body(&mut self, mut out: Option<&mut Vec<u8>>) -> serde_json::Result<()> {
        loop {
            if !self.ensure()? {
                return Err(Self::err("unterminated json string"));
            }
            let slice = &self.buf[self.pos..self.end];
            match memchr::memchr2(b'"', b'\\', slice) {
                Some(i) => {
                    if let Some(dst) = out.as_deref_mut() {
                        dst.extend_from_slice(&slice[..=i]);
                    }
                    self.pos += i + 1;
                    if slice[i] == b'"' {
                        return Ok(());
                    }
                    let Some(next) = self.next()? else {
                        return Err(Self::err("unterminated escape in json string"));
                    };
                    if let Some(dst) = out.as_deref_mut() {
                        dst.push(next);
                    }
                }
                None => {
                    if let Some(dst) = out.as_deref_mut() {
                        dst.extend_from_slice(slice);
                    }
                    self.pos = self.end;
                }
            }
        }
    }

    /// Skips one JSON value using `memchr3` SIMD scanning; when `out` is `Some`,
    /// copies the exact raw bytes of the value into `out`.
    fn skip_value(&mut self, mut out: Option<&mut Vec<u8>>) -> serde_json::Result<()> {
        self.skip_ws()?;
        let Some(first) = self.next()? else {
            return Err(Self::err("unexpected EOF expecting json value"));
        };
        if let Some(dst) = out.as_deref_mut() {
            dst.push(first);
        }
        match first {
            b'"' => self.skip_string_body(out),
            b'{' | b'[' => {
                // Lookup table for `"`, `{`, `}`, `[`, `]` so skipped packages
                // validate exact bracket nesting without losing byte-scan speed.
                static SKIP_LUT: [bool; 256] = {
                    let mut t = [false; 256];
                    t[b'"' as usize] = true;
                    t[b'{' as usize] = true;
                    t[b'}' as usize] = true;
                    t[b'[' as usize] = true;
                    t[b']' as usize] = true;
                    t
                };
                let mut stack: Vec<u8> = Vec::with_capacity(16);
                stack.push(if first == b'{' { b'}' } else { b']' });
                while let Some(&expect) = stack.last() {
                    if !self.ensure()? {
                        return Err(Self::err("unexpected EOF inside json container"));
                    }
                    let slice = &self.buf[self.pos..self.end];
                    match slice.iter().position(|&b| SKIP_LUT[b as usize]) {
                        Some(i) => {
                            let b = slice[i];
                            if let Some(dst) = out.as_deref_mut() {
                                dst.extend_from_slice(&slice[..=i]);
                            }
                            self.pos += i + 1;
                            match b {
                                b'"' => self.skip_string_body(out.as_deref_mut())?,
                                b'{' => stack.push(b'}'),
                                b'[' => stack.push(b']'),
                                b'}' | b']' => {
                                    if b != expect {
                                        return Err(Self::err("mismatched closing bracket"));
                                    }
                                    stack.pop();
                                }
                                _ => {}
                            }
                        }
                        None => {
                            if let Some(dst) = out.as_deref_mut() {
                                dst.extend_from_slice(slice);
                            }
                            self.pos = self.end;
                        }
                    }
                }
                Ok(())
            }
            _ => {
                // Primitive (true, false, null, number).
                loop {
                    if !self.ensure()? {
                        return Ok(());
                    }
                    let slice = &self.buf[self.pos..self.end];
                    if let Some(i) = slice
                        .iter()
                        .position(|&b| matches!(b, b',' | b'}' | b']') || b.is_ascii_whitespace())
                    {
                        if let Some(dst) = out.as_deref_mut() {
                            dst.extend_from_slice(&slice[..i]);
                        }
                        self.pos += i;
                        return Ok(());
                    }
                    if let Some(dst) = out.as_deref_mut() {
                        dst.extend_from_slice(slice);
                    }
                    self.pos = self.end;
                }
            }
        }
    }
}

fn decode_json_key(raw: &[u8], escaped: bool) -> serde_json::Result<Cow<'_, str>> {
    if !escaped {
        let s = std::str::from_utf8(&raw[1..raw.len() - 1])
            .map_err(|_| JsonScanner::<&[u8]>::err("invalid utf-8 in json key"))?;
        Ok(Cow::Borrowed(s))
    } else {
        let s: String = serde_json::from_slice(raw)?;
        Ok(Cow::Owned(s))
    }
}

/// Streams Debian's security tracker JSON with a `memchr`-accelerated byte
/// scanner, skipping unwanted packages with zero serde parsing or allocations
/// and deserializing wanted CVE entries one at a time.
pub fn extract_debian_packages<R: Read>(
    reader: R,
    wanted: &HashSet<&str>,
) -> serde_json::Result<DebianPackages> {
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    let mut scan = JsonScanner::new(reader);
    scan.skip_ws()?;
    if scan.next()? != Some(b'{') {
        return Err(JsonScanner::<R>::err("expected top-level object"));
    }
    let mut out = HashMap::with_capacity(wanted.len());
    let mut key_buf = Vec::with_capacity(64);
    let mut cve_key_buf = Vec::with_capacity(32);
    let mut cve_buf = Vec::with_capacity(4096);
    let mut first_pkg = true;
    loop {
        scan.skip_ws()?;
        match scan.peek()? {
            Some(b'}') => {
                let _ = scan.next()?;
                break;
            }
            Some(b',') if !first_pkg => {
                let _ = scan.next()?;
                scan.skip_ws()?;
            }
            Some(b'"') if first_pkg => {}
            _ => return Err(JsonScanner::<R>::err("expected package key or '}'")),
        }
        first_pkg = false;
        let escaped = scan.read_string(&mut key_buf)?;
        let pkg_name = decode_json_key(&key_buf, escaped)?;
        scan.skip_ws()?;
        if scan.next()? != Some(b':') {
            return Err(JsonScanner::<R>::err("expected ':' after package key"));
        }
        if !wanted.contains(pkg_name.as_ref()) {
            scan.skip_value(None)?;
            continue;
        }
        scan.skip_ws()?;
        if scan.peek()? != Some(b'{') {
            scan.skip_value(None)?;
            continue;
        }
        let _ = scan.next()?;
        let pkg_owned = pkg_name.into_owned();
        let mut sid_ver: Option<String> = None;
        let mut advs = Vec::new();
        let mut first_cve = true;
        loop {
            scan.skip_ws()?;
            match scan.peek()? {
                Some(b'}') => {
                    let _ = scan.next()?;
                    break;
                }
                Some(b',') if !first_cve => {
                    let _ = scan.next()?;
                    scan.skip_ws()?;
                }
                Some(b'"') if first_cve => {}
                _ => return Err(JsonScanner::<R>::err("expected CVE key or '}'")),
            }
            first_cve = false;
            let cve_esc = scan.read_string(&mut cve_key_buf)?;
            let cve = decode_json_key(&cve_key_buf, cve_esc)?.into_owned();
            scan.skip_ws()?;
            if scan.next()? != Some(b':') {
                return Err(JsonScanner::<R>::err("expected ':' after CVE key"));
            }
            cve_buf.clear();
            scan.skip_value(Some(&mut cve_buf))?;
            let mut de = serde_json::Deserializer::from_slice(&cve_buf);
            let sid_opt = CveEntrySeed.deserialize(&mut de)?;
            de.end()?;
            let Some(sid) = sid_opt else {
                continue;
            };
            if sid_ver.is_none() {
                if let Some(rv) = sid.repo_sid {
                    sid_ver = Some(upstream(&rv));
                }
            }
            if sid.status.as_deref() != Some("resolved") {
                continue;
            }
            let Some(raw_fixed) = sid.fixed_version.as_deref() else {
                continue;
            };
            if raw_fixed == "0" {
                continue;
            }
            let (fixed, backport) = match UPSTREAM_FIXES
                .iter()
                .find(|(p, c, _)| *p == pkg_owned.as_str() && *c == cve.as_str())
            {
                Some((_, _, v)) => ((*v).to_string(), false),
                None => (upstream(raw_fixed), is_debian_backport(raw_fixed)),
            };
            advs.push(Advisory {
                cve,
                fixed,
                unimportant: sid.urgency.as_deref() == Some("unimportant"),
                backport,
            });
        }
        out.insert(pkg_owned, (sid_ver, advs));
    }
    scan.skip_ws()?;
    if scan.peek()?.is_some() {
        return Err(JsonScanner::<R>::err("trailing data after json object"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Ordering::*;

    #[test]
    fn versions_compare_like_vercmp() {
        for (a, b, o) in [
            ("1.0", "1.0", Equal),
            ("1.0", "1.1", Less),
            ("1.10", "1.9", Greater),
            ("9.6p1", "10.0p1", Less),
            ("10.2p1", "10.2p2", Less),
            ("1.0", "1.0.1", Less),
            ("1.0a", "1.0", Less),
            ("1.0", "1.0b", Greater),
            ("7.3.9", "7.3.10", Less),
            ("143.0.7499.192", "143.0.7499.40", Greater),
            ("2.4", "2.4.0", Less),
            ("1.001", "1.1", Equal),
        ] {
            assert_eq!(vercmp(a, b), o, "{a} vs {b}");
            assert_eq!(vercmp(b, a), o.reverse(), "{b} vs {a}");
        }
    }

    #[test]
    fn upstream_versions_lose_distribution_marks() {
        assert_eq!(upstream("1:9.6p1-1"), "9.6p1");
        assert_eq!(upstream("2.4+dfsg-3"), "2.4");
        assert_eq!(upstream("7.3.9.arch1-1"), "7.3.9");
        assert_eq!(upstream("1.2.3~git20240101-1"), "1.2.3");
        assert_eq!(upstream("26.1.0-1"), "26.1.0");
        assert_eq!(upstream("1.9.17.p2-1"), "1.9.17p2");
        assert_eq!(upstream("5.6.1+really5.4.5-1"), "5.4.5");
        assert_eq!(upstream("2.9.2+really2.9.1+dfsg1-0.1"), "2.9.1");
        assert_eq!(upstream("2.0207+dfsg+really+2.0134-8"), "2.0134");
    }

    #[test]
    fn names_debian_uses() {
        assert_eq!(debian_name("linux-zen", ""), "linux");
        assert_eq!(debian_name("google-chrome", ""), "chromium");
        assert_eq!(debian_name("python", "3.13.11-1"), "python3.13");
        assert_eq!(debian_name("go", "2:1.26.2-1"), "golang-1.26");
        assert_eq!(debian_name("gnupg", ""), "gnupg2");
        assert_eq!(debian_name("bind", ""), "bind9");
        assert_eq!(debian_name("libcap", ""), "libcap2");
        assert_eq!(debian_name("polkit", ""), "policykit-1");
        assert_eq!(debian_name("procps-ng", ""), "procps");
        assert_eq!(debian_name("curl", ""), "curl");
        // Versions do not match Chromium's or sid's newer mainline branch, so
        // these stay unmapped.
        for pkg in [
            "brave-bin",
            "vivaldi",
            "microsoft-edge-stable-bin",
            "electron",
            "linux-lts",
            "nodejs-lts-jod",
            "libreoffice-still",
        ] {
            assert_eq!(debian_name(pkg, ""), pkg);
        }
    }

    fn adv(cve: &str, fixed: &str, unimportant: bool) -> Advisory {
        Advisory {
            cve: cve.into(),
            fixed: fixed.into(),
            unimportant,
            backport: false,
        }
    }

    #[test]
    fn an_update_fixes_what_was_fixed_between_its_versions() {
        let a = [
            adv("CVE-1", "1.1", false),
            adv("CVE-2", "1.3", false),
            adv("CVE-3", "1.4", false),
            adv("CVE-4", "0.9", false),
        ];
        let got: Vec<&str> = fixed_by("1.0-1", "1.3-1", &a)
            .iter()
            .map(|a| a.cve.as_str())
            .collect();
        assert_eq!(got, ["CVE-1", "CVE-2"]);
        // A rebuild fixes nothing it can see.
        assert!(fixed_by("1.0-1", "1.0-2", &a).is_empty());
    }

    #[test]
    fn exploited_counts_only_where_debian_says_it_matters() {
        let a = [
            adv("CVE-A", "10.0p1", true),
            adv("CVE-B", "10.0p1", false),
            adv("CVE-C", "10.0p1", false),
        ];
        let kev: HashMap<String, Exploited> = ["CVE-A", "CVE-B"]
            .iter()
            .map(|c| {
                (
                    c.to_string(),
                    Exploited {
                        cve: c.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let f = assess("openssh", "9.9p1-1", "10.0p1-1", &a, None, &kev);
        assert_eq!(f.fixes, 3);
        assert_eq!(f.exploited.len(), 1);
        assert_eq!(f.exploited[0].cve, "CVE-B");
    }

    #[test]
    fn chrome_ahead_of_sid_reports_debian_behind() {
        let kev: HashMap<String, Exploited> = [(
            "CVE-2026-1".to_string(),
            Exploited {
                cve: "CVE-2026-1".into(),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect();
        let a = [adv("CVE-2026-1", "156.0.0.1", false)];
        let ahead = assess(
            "google-chrome",
            "158.0.0.1-1",
            "159.0.8154.112-1",
            &a,
            Some("156.0.8078.159"),
            &kev,
        );
        assert!(ahead.exploited.is_empty());
        assert_eq!(ahead.debian_behind.as_deref(), Some("156.0.8078.159"));

        let spans = assess(
            "google-chrome",
            "155.0.0.1-1",
            "159.0.8154.112-1",
            &a,
            Some("156.0.8078.159"),
            &kev,
        );
        assert_eq!(spans.exploited.len(), 1);
        assert_eq!(spans.debian_behind.as_deref(), Some("156.0.8078.159"));
    }

    #[test]
    fn sudo_dot_patch_and_backport_handling() {
        let p: serde_json::Value = serde_json::from_str(
            r#"{
            "CVE-2025-32463": {"releases": {"sid": {"status": "resolved", "fixed_version": "1.9.16p2-3", "repositories": {"sid": "1.9.17p2-14"}, "urgency": "not yet assigned"}}},
            "CVE-2026-149763": {"releases": {"sid": {"status": "resolved", "fixed_version": "1.9.17p2-1", "repositories": {"sid": "1.9.17p2-14"}, "urgency": "low"}}}
        }"#,
        )
        .unwrap();
        assert_eq!(sid_version(&p).as_deref(), Some("1.9.17p2"));
        let advs = advisories_for("sudo", &p);
        let kev: HashMap<String, Exploited> = [(
            "CVE-2025-32463".to_string(),
            Exploited {
                cve: "CVE-2025-32463".into(),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect();
        // Arch `.p1` -> `.p2` must match Debian's `1.9.17p2`.
        let patch = assess(
            "sudo",
            "1.9.17.p1-1",
            "1.9.17.p2-1",
            &advs,
            Some("1.9.17p2"),
            &kev,
        );
        assert_eq!(patch.fixes, 1);
        assert!(patch.exploited.is_empty());
        // Debian's backport at 1.9.16p2-3 is overridden to upstream 1.9.17p1.
        let bp_old = assess(
            "sudo",
            "1.9.16.p1-1",
            "1.9.16.p2-1",
            &advs,
            Some("1.9.17p2"),
            &kev,
        );
        assert!(bp_old.exploited.is_empty());
        let bp_real = assess(
            "sudo",
            "1.9.17-1",
            "1.9.17.p1-1",
            &advs,
            Some("1.9.17p2"),
            &kev,
        );
        assert_eq!(bp_real.exploited.len(), 1);
        assert_eq!(bp_real.exploited[0].cve, "CVE-2025-32463");

        // An un-overridden backport with sudo's shape (fixed in 1.9.16p2-3,
        // sid at 1.9.17p2) flags only updates past the base while old < sid.
        let sudo_no_override = advisories_for("other-sudo", &p);
        let at_base = assess(
            "other-sudo",
            "1.9.16.p1-1",
            "1.9.16.p2-1",
            &sudo_no_override,
            Some("1.9.17p2"),
            &kev,
        );
        assert!(at_base.exploited.is_empty());
        assert!(at_base.uncertain.is_empty());
        let past_base = assess(
            "other-sudo",
            "1.9.17-1",
            "1.9.17.p1-1",
            &sudo_no_override,
            Some("1.9.17p2"),
            &kev,
        );
        assert!(past_base.exploited.is_empty());
        assert_eq!(past_base.uncertain.len(), 1);
        assert_eq!(past_base.uncertain[0].cve, "CVE-2025-32463");
        let past_sid = assess(
            "other-sudo",
            "1.9.17.p2-1",
            "1.9.18-1",
            &sudo_no_override,
            Some("1.9.17p2"),
            &kev,
        );
        assert!(past_sid.uncertain.is_empty());

        // Linux CVE-2026-52910 shape (fixed in 7.0.12-2, sid at 7.3.11):
        // 7.0.11->7.0.12 is silent, 7.0.12->7.0.13 is uncertain, and
        // 7.3.10->7.3.11 is silent even though old < sid.
        let lx: serde_json::Value = serde_json::from_str(
            r#"{"CVE-2026-52910": {"releases": {"sid": {"status": "resolved", "fixed_version": "7.0.12-2", "repositories": {"sid": "7.3.11-1"}, "urgency": "not yet assigned"}}}}"#,
        )
        .unwrap();
        let lx_kev: HashMap<String, Exploited> = [(
            "CVE-2026-52910".to_string(),
            Exploited {
                cve: "CVE-2026-52910".into(),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect();
        let lx_adv = advisories_for("linux", &lx);
        assert!(assess(
            "linux",
            "7.0.11-1",
            "7.0.12-1",
            &lx_adv,
            Some("7.3.11"),
            &lx_kev
        )
        .uncertain
        .is_empty());
        assert_eq!(
            assess(
                "linux",
                "7.0.12-1",
                "7.0.13-1",
                &lx_adv,
                Some("7.3.11"),
                &lx_kev
            )
            .uncertain
            .len(),
            1
        );
        assert!(assess(
            "linux",
            "7.3.10-1",
            "7.3.11-1",
            &lx_adv,
            Some("7.3.11"),
            &lx_kev
        )
        .uncertain
        .is_empty());

        // When sid itself is still at the backport base, moving past it is uncertain.
        let same_sid: serde_json::Value = serde_json::from_str(
            r#"{"CVE-2019-0193": {"releases": {"sid": {"status": "resolved", "fixed_version": "3.6.2-22", "repositories": {"sid": "3.6.2-28"}, "urgency": "high"}}}}"#,
        )
        .unwrap();
        let same_kev: HashMap<String, Exploited> = [(
            "CVE-2019-0193".to_string(),
            Exploited {
                cve: "CVE-2019-0193".into(),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect();
        let same_adv = advisories_for("lucene-solr", &same_sid);
        let got = assess(
            "lucene-solr",
            "3.6.2-1",
            "3.6.3-1",
            &same_adv,
            Some("3.6.2"),
            &same_kev,
        );
        assert_eq!(got.fixes, 0);
        assert!(got.exploited.is_empty());
        assert_eq!(got.uncertain.len(), 1);
        assert_eq!(got.uncertain[0].cve, "CVE-2019-0193");
    }

    #[test]
    fn curl_tilde_rc_fixes_match_final_release() {
        let p: serde_json::Value = serde_json::from_str(
            r#"{
            "CVE-2026-10536": {"releases": {"sid": {"status": "resolved", "fixed_version": "8.21.0~rc2-1", "urgency": "medium"}}},
            "CVE-2026-10537": {"releases": {"sid": {"status": "resolved", "fixed_version": "8.21.0~rc3-1", "urgency": "high"}}}
        }"#,
        )
        .unwrap();
        let advs = advisories_for("curl", &p);
        let kev: HashMap<String, Exploited> = [(
            "CVE-2026-10536".to_string(),
            Exploited {
                cve: "CVE-2026-10536".into(),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect();
        let final_rel = assess(
            "curl",
            "8.20.0-1",
            "8.21.0-1",
            &advs,
            Some("8.21.0~rc2"),
            &kev,
        );
        assert_eq!(final_rel.fixes, 2);
        assert_eq!(final_rel.exploited.len(), 1);
        assert_eq!(final_rel.exploited[0].cve, "CVE-2026-10536");
        assert_eq!(final_rel.debian_behind.as_deref(), Some("8.21.0~rc2"));

        // Moving from rc2 to final must not re-match rc2, only rc3.
        let from_rc = assess(
            "curl",
            "8.21.0~rc2-1",
            "8.21.0-1",
            &advs,
            Some("8.21.0"),
            &kev,
        );
        assert_eq!(from_rc.fixes, 1);
        assert!(from_rc.exploited.is_empty());
        assert!(from_rc.debian_behind.is_none());
    }

    #[test]
    fn advisories_from_the_tracker() {
        let p: serde_json::Value = serde_json::from_str(
            r#"{
            "CVE-1": {"releases": {"sid": {"status": "resolved", "fixed_version": "1:10.6p2-1", "urgency": "unimportant"}}},
            "CVE-2": {"releases": {"sid": {"status": "open", "urgency": "low"}}},
            "CVE-3": {"releases": {"sid": {"status": "resolved", "fixed_version": "0", "urgency": "low"}}},
            "CVE-4": {"releases": {"bookworm": {"status": "resolved", "fixed_version": "1.0"}}}
        }"#,
        )
        .unwrap();
        assert_eq!(advisories(&p), [adv("CVE-1", "10.6p2", true)]);
    }

    /// Every upgrade in pacman.log from 2026-11-06 to 2026-12-24, against
    /// the bugs on CISA's list (as of 2026-12-24) that Debian tracks. Only
    /// those can light the lamp, so they are all the test needs.
    fn replay() -> Vec<(String, Fixes)> {
        let deb: HashMap<String, serde_json::Value> =
            serde_json::from_str(include_str!("../testdata/security/debian-kev.json")).unwrap();
        let kev = parse_kev(include_str!("../testdata/security/kev.json")).unwrap();
        let mut out = vec![];
        for l in include_str!("../testdata/security/upgrades.log").lines() {
            let Some((stamp, rest)) = l.split_once("] [ALPM] upgraded ") else {
                continue;
            };
            let day = stamp.trim_start_matches('[').get(..10).unwrap_or_default();
            let Some((name, vers)) = rest.split_once(" (") else {
                continue;
            };
            let Some((old, new)) = vers.trim_end_matches(')').split_once(" -> ") else {
                continue;
            };
            let Some(p) = deb.get(&debian_name(name, new)) else {
                continue;
            };
            out.push((
                day.to_string(),
                assess(
                    name,
                    old,
                    new,
                    &advisories_for(&debian_name(name, new), p),
                    None,
                    &kev,
                ),
            ));
        }
        out
    }

    #[test]
    fn six_weeks_of_updates_light_nothing() {
        let r = replay();
        assert!(r.len() > 20, "the replay matched only {} upgrades", r.len());
        let lit: Vec<_> = r.iter().filter(|(_, f)| !f.exploited.is_empty()).collect();
        assert!(lit.is_empty(), "{lit:?}");
        // The OpenSSH bug of 2026-11-23 is on CISA's list, but only works
        // on systems built without PAM: Debian marks it unimportant.
        let ssh = r
            .iter()
            .find(|(d, f)| d == "2026-11-23" && f.name == "openssh")
            .unwrap();
        assert_eq!(ssh.1.fixes, 1);
    }

    #[test]
    fn a_chrome_update_for_an_exploited_bug_is_flagged() {
        let deb: HashMap<String, serde_json::Value> =
            serde_json::from_str(include_str!("../testdata/security/debian-kev.json")).unwrap();
        let kev = parse_kev(include_str!("../testdata/security/kev.json")).unwrap();
        let chromium = advisories(&deb[&debian_name("google-chrome", "")]);
        // The newest exploited Chrome bug, and Chrome from just before its fix.
        let newest = chromium
            .iter()
            .filter(|a| !a.unimportant && kev.contains_key(&a.cve))
            .max_by(|a, b| vercmp(&a.fixed, &b.fixed))
            .unwrap();
        // One build older than the fix.
        let mut parts: Vec<u64> = newest
            .fixed
            .split('.')
            .map(|p| p.parse().unwrap())
            .collect();
        *parts.last_mut().unwrap() -= 1;
        let before: Vec<String> = parts.iter().map(u64::to_string).collect();
        let before = format!("{}-1", before.join("."));
        let f = assess(
            "google-chrome",
            &before,
            &format!("{}-1", newest.fixed),
            &chromium,
            None,
            &kev,
        );
        assert!(f.exploited.iter().any(|e| e.cve == newest.cve), "{f:?}");
    }

    #[test]
    fn streaming_extractor_matches_dom_parser() {
        let raw = include_str!("../testdata/security/debian-kev.json");
        let dom: HashMap<String, serde_json::Value> = serde_json::from_str(raw).unwrap();
        let wanted: HashSet<&str> = dom.keys().map(String::as_str).collect();
        let streamed =
            extract_debian_packages(std::io::Cursor::new(raw.as_bytes()), &wanted).unwrap();
        assert_eq!(streamed.len(), dom.len());
        for (pkg, val) in &dom {
            let (s_sid, mut s_adv) = streamed[pkg].clone();
            let d_sid = sid_version(val);
            let mut d_adv = advisories_for(pkg, val);
            s_adv.sort_by(|a, b| a.cve.cmp(&b.cve));
            d_adv.sort_by(|a, b| a.cve.cmp(&b.cve));
            assert_eq!(s_sid, d_sid, "sid mismatch for {pkg}");
            assert_eq!(s_adv, d_adv, "advisories mismatch for {pkg}");
        }
    }

    #[test]
    fn scanner_handles_tiny_chunks_escapes_and_bad_input() {
        struct TinyReader<'a> {
            data: &'a [u8],
            pos: usize,
        }
        impl Read for TinyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = (self.data.len() - self.pos).min(buf.len()).min(17);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }
        let sample = r#"{
            "skip\"me": {"CVE-1": {"desc": "brace } { quote \" [ ] \\"}},
            "curl": {
                "CVE-2026-0001": {
                    "releases": {
                        "sid": {
                            "status": "resolved",
                            "fixed_version": "8.11.0-1",
                            "urgency": null,
                            "repositories": {"sid": "8.11.0-1"}
                        }
                    }
                }
            }
        }"#;
        let wanted = HashSet::from(["curl"]);
        let out = extract_debian_packages(
            TinyReader {
                data: sample.as_bytes(),
                pos: 0,
            },
            &wanted,
        )
        .unwrap();
        let (sid, adv) = &out["curl"];
        assert_eq!(sid.as_deref(), Some("8.11.0"));
        assert_eq!(adv.len(), 1);
        assert_eq!(adv[0].cve, "CVE-2026-0001");
        assert!(extract_debian_packages(std::io::Cursor::new(r#"{"curl": {"#), &wanted).is_err());
        assert!(extract_debian_packages(std::io::Cursor::new(r#"{} garbage"#), &wanted).is_err());
        assert!(extract_debian_packages(
            std::io::Cursor::new(r#"{"skip": [1, 2}, "curl": {}}"#),
            &wanted
        )
        .is_err());
    }

    #[test]
    fn kev_parser_tolerates_null_and_malformed_entries() {
        let json = r#"{"vulnerabilities":[
            null,
            42,
            "bad",
            [1, 2],
            {"cveID":"CVE-2026-1111","dateAdded":"2026-01-01","vulnerabilityName":null},
            {"cveID":null,"dateAdded":"2026-01-01","vulnerabilityName":"ignored"}
        ]}"#;
        let kev = parse_kev(json).unwrap();
        assert_eq!(kev.len(), 1);
        assert_eq!(kev["CVE-2026-1111"].what, "");
    }
}
