//! Pending updates: what `rh updates check` saves, and how it reads. The
//! check runs programs and asks the network, so a timer runs it, never the
//! daemon; `collect::updates` reads its file.

use crate::model::{Firmware, News, Update, UpdateGroup, Updates};
use serde::{Deserialize, Serialize};

/// A check older than this is said to be old.
pub const OLD_AFTER: f64 = 2.0 * 86_400.0;

/// What the last `rh updates check` found (`updates.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Checked {
    /// Unix seconds when the repositories were last read.
    pub at: f64,
    pub repo: Vec<Pending>,
    pub aur: Vec<Pending>,
    /// Recent Arch news, newest first.
    pub news: Vec<News>,
    /// Config files an update left to merge (`*.pacnew`, `*.pacsave`).
    pub merge: Vec<String>,
    /// What the last check could not read, one line each. The parts above
    /// keep what an earlier check found.
    pub errors: Vec<String>,
    /// What the pending updates fix, from Debian's and CISA's lists.
    pub security: crate::security::Checked,
    /// Firmware fwupd has an update for.
    pub firmware: Vec<Firmware>,
    /// Orphan packages from `pacman -Qdtq`.
    pub orphans: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Pending {
    pub name: String,
    pub old: String,
    pub new: String,
}

/// `name old -> new` lines, as `checkupdates` and `paru -Qua` print them.
pub fn parse_pending(text: &str) -> Vec<Pending> {
    text.lines()
        .filter_map(|l| {
            let l = crate::printable_cow(l);
            let mut f = l.split_whitespace();
            // paru ends a line it will skip with "[ignored]".
            let (name, old, arrow, new) = (f.next()?, f.next()?, f.next()?, f.next()?);
            if arrow != "->" || f.next().is_some() {
                return None;
            }
            Some(Pending {
                name: name.into(),
                old: old.into(),
                new: new.into(),
            })
        })
        .collect()
}

/// `fwupdmgr get-updates --json`: the newest release for each device that
/// has one. `None` when it is not that at all.
pub fn parse_firmware(json: &str) -> Option<Vec<Firmware>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let text = |v: &serde_json::Value, k: &str| {
        crate::printable(v.get(k).and_then(|t| t.as_str()).unwrap_or_default())
    };
    let list = v.get("Devices")?.as_array()?;
    let found = list.iter().filter_map(|d| {
        // Newest first.
        let r = d.get("Releases")?.as_array()?.first()?;
        let flags = d.get("Flags").and_then(|f| f.as_array());
        Some(Firmware {
            device: text(d, "Name"),
            old: text(d, "Version"),
            new: text(r, "Version"),
            summary: text(r, "Summary"),
            urgency: text(r, "Urgency"),
            reboot: flags.is_some_and(|f| {
                f.iter()
                    .any(|x| x == "needs-reboot" || x == "needs-shutdown")
            }),
        })
    });
    Some(found.filter(|f| !f.new.is_empty()).collect())
}

/// The version its authors gave it: no epoch, no package release.
pub fn upstream(v: &str) -> &str {
    let v = v.split_once(':').map_or(v, |(_, v)| v);
    v.rsplit_once('-').map_or(v, |(v, _)| v)
}

/// The leading number of a version.
fn major(v: &str) -> Option<u64> {
    let v = upstream(v);
    let end = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    v[..end].parse().ok()
}

/// Sorts one pending update. `kernels` are the installed kernel packages
/// (`linux`, `linux-lts`).
pub fn sort_one(p: &Pending, aur: bool, kernels: &[String]) -> Update {
    let same = upstream(&p.old) == upstream(&p.new);
    let is_kernel = kernels.contains(&p.name);
    let boots = is_kernel
        || kernels
            .iter()
            .any(|k| p.name.strip_prefix(k.as_str()) == Some("-headers"))
        || p.name.starts_with("nvidia")
        || p.name == "lib32-nvidia-utils";
    Update {
        name: p.name.clone(),
        old: p.old.clone(),
        new: p.new.clone(),
        aur,
        group: if boots {
            UpdateGroup::Boot
        } else if same {
            UpdateGroup::Rebuild
        } else {
            UpdateGroup::Changed
        },
        // Any new kernel package replaces the running one's modules, a
        // rebuild included; the driver only when its version moves.
        reboot: is_kernel || (p.name == "nvidia-utils" && !same),
        big: !same && major(&p.new) > major(&p.old),
    }
}

impl Update {
    /// "24.1.9 → 26.1.0", or "rebuilt".
    pub fn change(&self) -> String {
        let (old, new) = (upstream(&self.old), upstream(&self.new));
        if old == new {
            return "rebuilt".into();
        }
        // Arch marks its kernels "7.3.9.arch1"; that only matters when
        // nothing else moved.
        fn bare(v: &str) -> &str {
            v.split(".arch").next().unwrap_or(v)
        }
        let (a, b) = (bare(old), bare(new));
        if a == b {
            format!("{old} → {new}")
        } else {
            format!("{a} → {b}")
        }
    }

    /// What is worth knowing besides its version: "big jump, AUR".
    pub fn note(&self) -> String {
        match (self.big, self.aur) {
            (true, true) => "big jump, AUR",
            (true, false) => "big jump",
            (false, true) => "AUR",
            (false, false) => "",
        }
        .into()
    }
}

impl Updates {
    pub fn count(&self, group: UpdateGroup) -> usize {
        self.pending.iter().filter(|u| u.group == group).count()
    }

    /// The tab's first line. `running` names a Switchyard job at work, which
    /// a reboot would cut short.
    pub fn sentence(&self, running: Option<&str>, now: f64) -> String {
        if let Some(r) = &self.reboot {
            let mut s = format!("Reboot due. {}", r.text());
            if let Some(job) = running {
                s.push_str(&format!(" Let {job} finish first."));
            }
            return s;
        }
        if self.checked <= 0.0 {
            return "Nobody has looked for updates yet. `rh updates check` does, and a daily timer keeps this current.".into();
        }
        let n = self.pending.len();
        let when = if now - self.checked > OLD_AFTER {
            format!(" as of {} ago", crate::duration(now - self.checked))
        } else {
            String::new()
        };
        let firmware = match self.firmware.len() {
            0 => String::new(),
            1 => " There is new firmware for 1 device.".into(),
            f => format!(" There is new firmware for {f} devices."),
        };
        if n == 0 && !firmware.is_empty() {
            return format!("The packages are up to date{when}.{firmware}");
        }
        if n == 0 {
            return format!("Up to date{when}.");
        }
        let things = if n == 1 { "update" } else { "updates" };
        let mut s = format!("{n} {things}{when}");
        match self.count(UpdateGroup::Rebuild) {
            0 => {}
            r if r == n => s.push_str(", only rebuilds"),
            1 => s.push_str(", and 1 is only a rebuild"),
            r => s.push_str(&format!(", and {r} are only rebuilds")),
        }
        s.push('.');
        if self.pending.iter().any(|u| u.reboot) {
            s.push_str(" This one ends in a reboot");
            if let Some(job) = running {
                s.push_str(&format!(", so let {job} finish first"));
            }
            s.push('.');
        }
        s.push_str(&firmware);
        s
    }
}

/// Decodes the entities RSS text carries.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|e| *e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let c = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => name
                .strip_prefix('#')
                .and_then(|n| match n.strip_prefix(['x', 'X']) {
                    Some(h) => u32::from_str_radix(h, 16).ok(),
                    None => n.parse().ok(),
                })
                .and_then(char::from_u32),
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Days from 1970-01-01 to a date in the Gregorian calendar.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Unix seconds for a date, a time and an offset (`+0000`, `-0600`).
fn unix(y: i64, mo: i64, d: i64, hms: &str, offset: &str) -> Option<f64> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mut t = hms.split(':').map(|x| x.parse::<i64>().ok());
    let (h, m, s) = (t.next()??, t.next()??, t.next()??);
    let sign = if offset.starts_with('-') { -1 } else { 1 };
    let off: i64 = offset.trim_start_matches(['+', '-']).parse().ok()?;
    let off = sign * (off / 100 * 3600 + off % 100 * 60);
    Some((days(y, mo, d) * 86_400 + h * 3600 + m * 60 + s - off) as f64)
}

/// "Tue, 08 Dec 2026 15:42:33 +0000".
fn rss_date(s: &str) -> Option<f64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut f = s.split_whitespace();
    let (_, d, mo, y, hms, off) = (
        f.next()?,
        f.next()?,
        f.next()?,
        f.next()?,
        f.next()?,
        f.next()?,
    );
    if f.next().is_some() {
        return None;
    }
    let mo = MONTHS.iter().position(|m| *m == mo)? as i64 + 1;
    unix(y.parse().ok()?, mo, d.parse().ok()?, hms, off)
}

/// The stamp on a pacman.log line: "[2026-12-16T19:45:34-0600] ...".
pub fn log_time(line: &str) -> Option<f64> {
    let stamp = line.strip_prefix('[')?.split_once(']')?.0;
    let (date, time) = stamp.split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>().ok());
    let (hms, off) = (time.get(..8)?, time.get(8..)?);
    unix(d.next()??, d.next()??, d.next()??, hms, off)
}

/// Arch's news feed, newest first. Only links to archlinux.org are kept,
/// since a click opens them.
pub fn parse_news(feed: &str) -> Vec<News> {
    let tag = |item: &str, open: &str, close: &str| -> Option<String> {
        let from = item.find(open)? + open.len();
        let to = from + item[from..].find(close)?;
        let s = item[from..to].trim();
        let s = s
            .strip_prefix("<![CDATA[")
            .and_then(|s| s.strip_suffix("]]>"))
            .unwrap_or(s);
        let un = unescape(s);
        Some(crate::printable_cow(&un).into_owned())
    };
    feed.split("<item>")
        .skip(1)
        .filter_map(|item| {
            Some(News {
                title: crate::truncate_chars(&tag(item, "<title>", "</title>")?, 200),
                link: tag(item, "<link>", "</link>")
                    .filter(|l| l.starts_with("https://archlinux.org/"))?,
                at: rss_date(&tag(item, "<pubDate>", "</pubDate>")?)?,
            })
        })
        .take(10)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Reboot;

    const LIST: &str = "\
linux 7.3.8.arch1-1 -> 7.3.9.arch1-1
linux-headers 7.3.8.arch1-1 -> 7.3.9.arch1-1
linux-api-headers 7.3-1 -> 7.4-1
nvidia-open 620.85.02-3 -> 620.85.02-4
xorg-xwayland 24.1.9-1 -> 26.1.0-1
nodejs 26.15.0-1 -> 26.15.1-1
libgnomekbd 1:3.28.1-2 -> 1:3.28.1-3
clang 23.1.7-1 -> 23.1.7-2
waybar 0.14-1 -> 0.15-1 [ignored]
:: a line that is no update
";

    fn sorted() -> Vec<Update> {
        parse_pending(LIST)
            .iter()
            .map(|p| sort_one(p, false, &["linux".into()]))
            .collect()
    }

    #[test]
    fn firmware_comes_from_fwupdmgr_json() {
        let f = parse_firmware(include_str!("../testdata/fwupd-updates.json")).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].device, "UEFI dbx");
        assert_eq!((&*f[0].old, &*f[0].new), ("20260402", "20260707"));
        assert_eq!(f[0].urgency, "high");
        assert!(f[0].reboot);
        // An error report is not "no updates".
        assert!(parse_firmware(r#"{"Error":{"Code":9}}"#).is_none());
    }

    #[test]
    fn updates_sort_by_what_they_do() {
        let u = sorted();
        assert_eq!(u.len(), 8);
        let of = |g| -> Vec<&str> {
            u.iter()
                .filter(|u| u.group == g)
                .map(|u| u.name.as_str())
                .collect()
        };
        assert_eq!(
            of(UpdateGroup::Boot),
            ["linux", "linux-headers", "nvidia-open"]
        );
        assert_eq!(
            of(UpdateGroup::Changed),
            ["linux-api-headers", "xorg-xwayland", "nodejs"]
        );
        assert_eq!(of(UpdateGroup::Rebuild), ["libgnomekbd", "clang"]);
        let big: Vec<&str> = u
            .iter()
            .filter(|u| u.big)
            .map(|u| u.name.as_str())
            .collect();
        assert_eq!(big, ["xorg-xwayland"]);
        assert_eq!(u[0].change(), "7.3.8 → 7.3.9");
        assert_eq!(u[4].change(), "24.1.9 → 26.1.0");
        assert_eq!(u[7].change(), "rebuilt");
        let reboot: Vec<&str> = u
            .iter()
            .filter(|u| u.reboot)
            .map(|u| u.name.as_str())
            .collect();
        assert_eq!(reboot, ["linux"]);
    }

    #[test]
    fn the_sentence_says_what_the_update_costs() {
        let now = 1_000_000.0;
        let mut u = Updates {
            checked: now - 3600.0,
            pending: sorted(),
            ..Default::default()
        };
        assert_eq!(
            u.sentence(None, now),
            "8 updates, and 2 are only rebuilds. This one ends in a reboot."
        );
        assert_eq!(
            u.sentence(Some("Picture Disc"), now),
            "8 updates, and 2 are only rebuilds. This one ends in a reboot, so let Picture Disc finish first."
        );
        u.pending.retain(|u| u.group == UpdateGroup::Rebuild);
        u.checked = now - 3.0 * 86_400.0;
        assert_eq!(
            u.sentence(None, now),
            "2 updates as of 3d 0h ago, only rebuilds."
        );
        u.pending.clear();
        u.checked = now;
        assert_eq!(u.sentence(None, now), "Up to date.");
        u.checked = 0.0;
        assert!(u.sentence(None, now).starts_with("Nobody has looked"));
        u.reboot = Some(Reboot {
            what: "kernel".into(),
            running: "7.3.8".into(),
            installed: "7.3.9".into(),
            since: 0.0,
        });
        assert_eq!(
            u.sentence(Some("Picture Disc"), now),
            "Reboot due. Linux 7.3.8 is running and 7.3.9 is installed. New USB devices may not work until you reboot. Let Picture Disc finish first."
        );
    }

    #[test]
    fn news_from_the_feed() {
        // Trimmed from archlinux.org/feeds/news on 2026-12-17.
        let feed = r#"<rss><channel><title>Arch Linux: Recent news updates</title><link>https://archlinux.org/news/</link><item><title>Delays in onboarding</title><link>https://archlinux.org/news/delays-in-onboarding/</link><description>&lt;p&gt;Onboarding&lt;/p&gt;</description><pubDate>Tue, 08 Dec 2026 15:42:33 +0000</pubDate><guid isPermaLink="false">tag</guid></item><item><title>Update to php &gt;= 8.5.12 &amp;#38; more</title><link>https://archlinux.org/news/php/</link><pubDate>Wed, 21 Oct 2026 08:00:00 +0200</pubDate></item><item><title>Elsewhere</title><link>https://example.com/</link><pubDate>Wed, 21 Oct 2026 08:00:00 +0000</pubDate></item></channel></rss>"#;
        let n = parse_news(feed);
        assert_eq!(n.len(), 2);
        assert_eq!(n[0].title, "Delays in onboarding");
        assert_eq!(n[0].at, 1_796_744_553.0);
        assert_eq!(n[1].title, "Update to php >= 8.5.12 &#38; more");
        assert_eq!(n[1].at, 1_792_562_400.0);
        assert!(parse_news("<html>502</html>").is_empty());
    }

    #[test]
    fn log_stamps() {
        assert_eq!(
            log_time("[2026-12-16T19:45:34-0600] [PACMAN] starting full system upgrade"),
            Some(1_797_471_934.0)
        );
        assert_eq!(log_time("[1970-01-01T00:00:00+0000] x"), Some(0.0));
        assert_eq!(log_time("nonsense"), None);
        assert_eq!(log_time("[2026-12-16 19:45] old style"), None);
    }
}
