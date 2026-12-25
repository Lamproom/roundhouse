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
    /// How many bugs it fixes.
    pub fixes: usize,
    /// The fixed bugs attackers use, less those Debian marks `unimportant`.
    pub exploited: Vec<Exploited>,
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
}

/// The version without epoch, package release or a distribution's marks
/// ("1:9.6p1-1" is "9.6p1", "2.4+dfsg-3" is "2.4", "7.3.9.arch1-1" is
/// "7.3.9").
pub fn upstream(v: &str) -> &str {
    let v = crate::updates::upstream(v);
    let mut end = v.len();
    for mark in ["arch", "dfsg", "ds", "really", "git", "deb"] {
        for sep in ['.', '+', '~'] {
            if let Some(i) = v.find(&format!("{sep}{mark}")) {
                end = end.min(i);
            }
        }
    }
    &v[..end]
}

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
    ("linux-lts", "linux"),
    ("linux-zen", "linux"),
    ("linux-hardened", "linux"),
    ("linux-rt", "linux"),
    ("linux-firmware", "firmware-nonfree"),
    ("google-chrome", "chromium"),
    ("chromium", "chromium"),
    ("brave-bin", "chromium"),
    ("vivaldi", "chromium"),
    ("microsoft-edge-stable-bin", "chromium"),
    ("electron", "chromium"),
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
    ("qt5-webengine", "qtwebengine-opensource-src"),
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
    ("python-pipx", "pipx"),
    ("python-jinja", "jinja2"),
    ("python-requests", "requests"),
    ("python-urllib3", "python-urllib3"),
    ("python-cryptography", "python-cryptography"),
    ("python-setuptools", "setuptools"),
    ("python-pillow", "pillow"),
    ("nodejs-lts-jod", "nodejs"),
    ("vim-runtime", "vim"),
    ("gvim", "vim"),
    ("wireshark-cli", "wireshark"),
    ("wireshark-qt", "wireshark"),
    ("libreoffice-fresh", "libreoffice"),
    ("libreoffice-still", "libreoffice"),
    ("gst-plugins-base", "gst-plugins-base1.0"),
    ("gst-plugins-base-libs", "gst-plugins-base1.0"),
    ("gst-plugins-good", "gst-plugins-good1.0"),
    ("gst-plugins-bad", "gst-plugins-bad1.0"),
    ("gst-plugins-bad-libs", "gst-plugins-bad1.0"),
    ("gst-plugins-ugly", "gst-plugins-ugly1.0"),
    ("gstreamer", "gstreamer1.0"),
    ("libssh2", "libssh2"),
    ("openssh", "openssh"),
    ("go", "golang-defaults"),
    ("ruby", "ruby-defaults"),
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

/// Debian's name for an Arch package: from the table, Python's own by its
/// version ("python" 3.13.1 is "python3.13"), else the same name.
pub fn debian_name(arch: &str, version: &str) -> String {
    if let Some((_, d)) = NAMES.iter().find(|(a, _)| *a == arch) {
        return (*d).to_string();
    }
    if arch == "python" {
        let mut parts = upstream(version).split('.');
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            return format!("python{a}.{b}");
        }
    }
    arch.to_string()
}

/// The bugs an update from `old` to `new` fixes: Debian fixed each in a
/// version newer than `old` and no newer than `new`.
pub fn fixed_by<'a>(old: &str, new: &str, advisories: &'a [Advisory]) -> Vec<&'a Advisory> {
    let (old, new) = (upstream(old), upstream(new));
    if old == new {
        return vec![];
    }
    advisories
        .iter()
        .filter(|a| {
            vercmp(old, &a.fixed) == Ordering::Less && vercmp(&a.fixed, new) != Ordering::Greater
        })
        .collect()
}

/// What one pending update fixes, and which of those bugs are exploited.
pub fn assess(
    name: &str,
    old: &str,
    new: &str,
    advisories: &[Advisory],
    kev: &HashMap<String, Exploited>,
) -> Fixes {
    let fixed = fixed_by(old, new, advisories);
    Fixes {
        name: name.to_string(),
        fixes: fixed.len(),
        exploited: fixed
            .iter()
            .filter(|a| !a.unimportant)
            .filter_map(|a| kev.get(&a.cve).cloned())
            .collect(),
    }
}

/// Debian's tracker entries for one source package
/// (`{"CVE-...": {"releases": {"sid": {...}}}}`), as advisories: the bugs
/// unstable has resolved, with the version that did.
pub fn advisories(package: &serde_json::Value) -> Vec<Advisory> {
    let Some(map) = package.as_object() else {
        return vec![];
    };
    map.iter()
        .filter_map(|(cve, entry)| {
            let sid = entry.get("releases")?.get("sid")?;
            if sid.get("status")?.as_str()? != "resolved" {
                return None;
            }
            let fixed = sid.get("fixed_version")?.as_str()?;
            // "0": never affected.
            if fixed == "0" {
                return None;
            }
            Some(Advisory {
                cve: cve.clone(),
                fixed: upstream(fixed).to_string(),
                unimportant: sid.get("urgency").and_then(|u| u.as_str()) == Some("unimportant"),
            })
        })
        .collect()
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
    }

    #[test]
    fn names_debian_uses() {
        assert_eq!(debian_name("linux-lts", ""), "linux");
        assert_eq!(debian_name("google-chrome", ""), "chromium");
        assert_eq!(debian_name("python", "3.13.11-1"), "python3.13");
        assert_eq!(debian_name("curl", ""), "curl");
    }

    fn adv(cve: &str, fixed: &str, unimportant: bool) -> Advisory {
        Advisory {
            cve: cve.into(),
            fixed: fixed.into(),
            unimportant,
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
        let f = assess("openssh", "9.9p1-1", "10.0p1-1", &a, &kev);
        assert_eq!(f.fixes, 3);
        assert_eq!(f.exploited.len(), 1);
        assert_eq!(f.exploited[0].cve, "CVE-B");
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
                assess(name, old, new, &advisories(p), &kev),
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
            &kev,
        );
        assert!(f.exploited.iter().any(|e| e.cve == newest.cve), "{f:?}");
    }
}
