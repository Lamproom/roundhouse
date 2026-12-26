//! Which pending updates fix a security bug, and which of those bugs
//! attackers are known to use. Two lists say so: Debian's security tracker
//! (which version fixed each bug, and whether Debian thinks it matters) and
//! CISA's known exploited vulnerabilities. Arch publishes too little to go
//! on. `rh updates check` downloads both; this module only compares.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;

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
}

/// The version without epoch, package release or a distribution's marks
/// ("1:9.6p1-1" is "9.6p1", "2.4+dfsg-3" is "2.4", "7.3.9.arch1-1" is
/// "7.3.9", "5.6.1+really5.4.5-1" is "5.4.5", "1.9.17.p2-1" is "1.9.17p2").
pub fn upstream(v: &str) -> String {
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
    for mark in ["arch", "dfsg", "ds", "git", "deb"] {
        for sep in ['.', '+', '~'] {
            if let Some(i) = v.find(&format!("{sep}{mark}")) {
                end = end.min(i);
            }
        }
    }
    let v = &v[..end];
    // Arch writes patch releases as `1.9.17.p2`; Debian writes `1.9.17p2`.
    let vb = v.as_bytes();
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
    String::from_utf8(out).unwrap_or_else(|_| v.to_string())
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

/// Arch packages Debian builds from a source package of another name.
const NAMES: &[(&str, &str)] = &[
    ("linux", "linux"),
    ("linux-zen", "linux"),
    ("linux-hardened", "linux"),
    ("linux-rt", "linux"),
    ("linux-firmware", "firmware-nonfree"),
    ("google-chrome", "chromium"),
    ("chromium", "chromium"),
    ("firefox", "firefox"),
    ("thunderbird", "thunderbird"),
    ("xorg-xwayland", "xwayland"),
    ("xorg-server", "xorg-server"),
    ("xorg-server-common", "xorg-server"),
    ("xorg-server-xvfb", "xorg-server"),
    ("xorg-server-xephyr", "xorg-server"),
    ("nvidia-open", "nvidia-open-gpu-kernel-modules"),
    ("nvidia-open-dkms", "nvidia-open-gpu-kernel-modules"),
    ("nvidia-utils", "nvidia-graphics-drivers"),
    ("gnutls", "gnutls28"),
    ("xz", "xz-utils"),
    ("sqlite", "sqlite3"),
    ("libpng", "libpng1.6"),
    ("libtiff", "tiff"),
    ("rust", "rustc"),
    ("docker", "docker.io"),
    ("qt5-base", "qtbase-opensource-src"),
    ("qt6-webengine", "qt6-webengine"),
    ("webkit2gtk", "webkit2gtk"),
    ("webkit2gtk-4.1", "webkit2gtk"),
    ("webkitgtk-6.0", "webkit2gtk"),
    ("libxml2", "libxml2"),
    ("lib32-glibc", "glibc"),
    ("lib32-openssl", "openssl"),
    ("lib32-curl", "curl"),
    ("libcurl-gnutls", "curl"),
    ("python-pip", "python-pip"),
    ("python-jinja", "jinja2"),
    ("python-requests", "requests"),
    ("python-urllib3", "python-urllib3"),
    ("python-cryptography", "python-cryptography"),
    ("python-setuptools", "setuptools"),
    ("python-pillow", "pillow"),
    ("vim-runtime", "vim"),
    ("gvim", "vim"),
    ("wireshark-cli", "wireshark"),
    ("wireshark-qt", "wireshark"),
    ("libreoffice-fresh", "libreoffice"),
    ("gst-plugins-base", "gst-plugins-base1.0"),
    ("gst-plugins-base-libs", "gst-plugins-base1.0"),
    ("gst-plugins-good", "gst-plugins-good1.0"),
    ("gst-plugins-bad", "gst-plugins-bad1.0"),
    ("gst-plugins-bad-libs", "gst-plugins-bad1.0"),
    ("gst-plugins-ugly", "gst-plugins-ugly1.0"),
    ("gstreamer", "gstreamer1.0"),
    ("libssh2", "libssh2"),
    ("openssh", "openssh"),
    ("gnupg", "gnupg2"),
    ("bind", "bind9"),
    ("libcap", "libcap2"),
    ("polkit", "policykit-1"),
    ("procps-ng", "procps"),
    ("perl", "perl"),
    ("binutils", "binutils"),
    ("cups", "cups"),
    ("cups-filters", "cups-filters"),
    ("imagemagick", "imagemagick"),
    ("ghostscript", "ghostscript"),
    ("poppler", "poppler"),
    ("poppler-glib", "poppler"),
    ("nss", "nss"),
    ("libjpeg-turbo", "libjpeg-turbo"),
    ("freetype2", "freetype"),
    ("harfbuzz", "harfbuzz"),
    ("expat", "expat"),
    ("zlib", "zlib"),
    ("bzip2", "bzip2"),
    ("pam", "pam"),
    ("shadow", "shadow"),
    ("util-linux", "util-linux"),
    ("util-linux-libs", "util-linux"),
    ("systemd-libs", "systemd"),
    ("glib2", "glib2.0"),
    ("gtk3", "gtk+3.0"),
    ("gtk4", "gtk4"),
    ("dbus", "dbus"),
    ("libx11", "libx11"),
    ("libxpm", "libxpm"),
    ("mesa", "mesa"),
    ("pipewire", "pipewire"),
    ("ffmpeg", "ffmpeg"),
    ("libvpx", "libvpx"),
    ("libwebp", "libwebp"),
    ("libarchive", "libarchive"),
    ("libgcrypt", "libgcrypt20"),
    ("krb5", "krb5"),
    ("unzip", "unzip"),
    ("tar", "tar"),
    ("less", "less"),
];

/// Debian's name for an Arch package: from the table, Python's and Go's own by
/// their version ("python" 3.13.1 is "python3.13", "go" 2:1.26.2-1 is
/// "golang-1.26"), else the same name.
pub fn debian_name(arch: &str, version: &str) -> String {
    if let Some((_, d)) = NAMES.iter().find(|(a, _)| *a == arch) {
        return (*d).to_string();
    }
    if arch == "python" {
        let up = upstream(version);
        let mut parts = up.split('.');
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            return format!("python{a}.{b}");
        }
    }
    if arch == "go" {
        let up = upstream(version);
        let mut parts = up.split('.');
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            return format!("golang-{a}.{b}");
        }
    }
    arch.to_string()
}

/// Compares normalized upstream versions like `vercmp`, treating patch
/// releases such as `1.9.17p1` as newer than `1.9.17` (rpmvercmp treats bare
/// trailing letters as prerelease) and Debian `~` prereleases (`8.21.0~rc2`)
/// as older than their final release (`8.21.0`).
fn cmp_upstream(a: &str, b: &str) -> Ordering {
    fn key(v: &str) -> String {
        let vb = v.as_bytes();
        let mut out = Vec::with_capacity(vb.len() + 2);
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
        String::from_utf8(out).unwrap_or_else(|_| v.to_string())
    }
    let (mut ia, mut ib) = (a.split('~'), b.split('~'));
    loop {
        match (ia.next(), ib.next()) {
            (Some(x), Some(y)) => {
                let o = vercmp(&key(x), &key(y));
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
    let (old_up, new_up) = (upstream(old), upstream(new));
    let fixed = fixed_by(old, new, advisories);
    let debian_behind = sid
        .filter(|s| cmp_upstream(&new_up, s) == Ordering::Greater)
        .map(String::from);
    let uncertain = if old_up == new_up {
        vec![]
    } else {
        advisories
            .iter()
            .filter(|a| {
                a.backport
                    && !a.unimportant
                    && cmp_upstream(&new_up, &a.fixed) == Ordering::Greater
                    && sid.is_none_or(|s| {
                        cmp_upstream(&old_up, s) == Ordering::Less
                            || cmp_upstream(s, &a.fixed) == Ordering::Equal
                    })
                    && near_base(&old_up, &a.fixed)
            })
            .filter_map(|a| kev.get(&a.cve).cloned())
            .collect()
    };
    Fixes {
        name: name.to_string(),
        old: old.to_string(),
        new: new.to_string(),
        fixes: fixed.len(),
        exploited: fixed
            .iter()
            .filter(|a| !a.unimportant)
            .filter_map(|a| kev.get(&a.cve).cloned())
            .collect(),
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

/// CISA's catalog (`{"vulnerabilities": [{"cveID", "dateAdded", ...}]}`).
pub fn parse_kev(text: &str) -> Option<HashMap<String, Exploited>> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let list = v.get("vulnerabilities")?.as_array()?;
    let s = |e: &serde_json::Value, k: &str| {
        crate::printable(e.get(k).and_then(|x| x.as_str()).unwrap_or_default())
    };
    let out: HashMap<String, Exploited> = list
        .iter()
        .map(|e| {
            let cve = s(e, "cveID");
            (
                cve.clone(),
                Exploited {
                    cve,
                    added: s(e, "dateAdded"),
                    what: crate::truncate_chars(&s(e, "vulnerabilityName"), 160),
                },
            )
        })
        .filter(|(c, _)| c.starts_with("CVE-"))
        .collect();
    (!out.is_empty()).then_some(out)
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
}
