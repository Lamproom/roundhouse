//! What the kernel's own counters miss: units systemd-oomd killed, and
//! programs that dumped core. Both are in the journal, whose files take
//! systemd's own tools to read, so a helper thread asks `journalctl` and
//! `coredumpctl` once a minute and a sample only reads the last answer.
//!
//! systemd-oomd kills with plain signals, so neither `/proc/vmstat` nor a
//! cgroup's `memory.events` counts its kills: `oom_kill` in both is the
//! kernel's OOM killer alone. The manager that owned the unit logs each one
//! with a message id of its own.

use crate::background::{output_within, Job};
use crate::model::{Crash, OomdKill};
use serde::Deserialize;
use std::process::Command;
use std::time::Duration;

const EVERY: Duration = Duration::from_secs(60);
const DEADLINE: Duration = Duration::from_secs(20);
/// How long a kill stays worth saying, as for the kernel's.
const OOMD_FOR: f64 = 600.0;
/// How long a crash does: overnight ones are still there in the morning.
const CRASH_FOR: f64 = 86_400.0;
/// Programs listed at most.
const MOST: usize = 20;

/// `SD_MESSAGE_UNIT_OOMD_KILL`: "systemd-oomd killed some process(es) in this
/// unit."
const OOMD_KILL: &str = "MESSAGE_ID=d989611b15e44c9dbf31e3c81256e4ed";
/// `SD_MESSAGE_COREDUMP`: "Process dumped core."
const COREDUMP_MSG: &str = "MESSAGE_ID=fc2e22bc6ee647b6b90729ab34a250b1";

/// One core dump, as `coredumpctl list --json=short` or `journalctl` prints it.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Dump {
    /// Microseconds since 1970.
    time: u64,
    pid: u32,
    sig: i32,
    /// `si_code` from `COREDUMP_CODE` when read from the journal.
    code: Option<i32>,
    exe: Option<String>,
    /// Process cgroup from `COREDUMP_CGROUP` when read from the journal.
    cgroup: Option<String>,
}

pub fn parse_dumps(json: &str) -> Option<Vec<Dump>> {
    if json.trim().is_empty() {
        return Some(vec![]);
    }
    serde_json::from_str(json).ok()
}

/// Core dumps from `journalctl -o json` lines for `COREDUMP_MSG`.
pub fn parse_journal_dumps(lines: &str) -> Vec<Dump> {
    lines
        .lines()
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            let text = |k: &str| v.get(k)?.as_str();
            let num_u64 = |k: &str| text(k)?.parse::<u64>().ok();
            let time = num_u64("COREDUMP_TIMESTAMP").or_else(|| num_u64("__REALTIME_TIMESTAMP"))?;
            let pid = text("COREDUMP_PID")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            let sig = text("COREDUMP_SIGNAL")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0);
            let code = text("COREDUMP_CODE").and_then(|s| s.parse::<i32>().ok());
            let exe = text("COREDUMP_EXE").map(String::from);
            let cgroup = text("COREDUMP_CGROUP").map(String::from);
            Some(Dump {
                time,
                pid,
                sig,
                code,
                exe,
                cgroup,
            })
        })
        .collect()
}

/// Signals that dump core without anything having gone wrong: Ctrl-\, a CPU
/// or file size limit somebody set, or `SI_USER` (0, an explicit `kill(2)`).
fn asked_for(signal: i32, code: Option<i32>) -> bool {
    matches!(signal, 3 | 24 | 25) || code == Some(0)
}

/// Whether `text` matches `pattern`, where `*` stands for anything.
pub fn glob(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut i, mut j) = (0, 0);
    // Where to go on from when a guess about the last `*` was too short.
    let mut back: Option<(usize, usize)> = None;
    while j < t.len() {
        if p.get(i) == Some(&b'*') {
            back = Some((i + 1, j));
            i += 1;
        } else if p.get(i) == Some(&t[j]) {
            i += 1;
            j += 1;
        } else if let Some((pi, tj)) = back {
            back = Some((pi, tj + 1));
            i = pi;
            j = tj + 1;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == b'*')
}

/// Crashes in the day before `now` by program, newest first, without the
/// ones `ignore` or `ignore_cgroups` names.
pub fn crashes(
    dumps: &[Dump],
    ignore: &[String],
    ignore_cgroups: &[String],
    now: f64,
) -> Vec<Crash> {
    let ignore: Vec<String> = ignore
        .iter()
        .map(|p| crate::paths::expand(p).to_string_lossy().into_owned())
        .collect();
    let mut out: Vec<Crash> = vec![];
    for d in dumps {
        let at = d.time as f64 / 1e6;
        if now - at > CRASH_FOR || asked_for(d.sig, d.code) {
            continue;
        }
        let exe = crate::printable(d.exe.as_deref().unwrap_or_default());
        if ignore.iter().any(|p| glob(p, &exe)) {
            continue;
        }
        if d.cgroup
            .as_deref()
            .is_some_and(|cg| ignore_cgroups.iter().any(|p| glob(p, cg)))
        {
            continue;
        }
        let i = match out.iter().position(|c| c.exe == exe) {
            Some(i) => i,
            None => {
                out.push(Crash {
                    exe,
                    ..Default::default()
                });
                out.len() - 1
            }
        };
        let c = &mut out[i];
        c.times += 1;
        if at >= c.at {
            (c.at, c.signal, c.pid) = (at, d.sig, d.pid);
        }
    }
    out.sort_by(|a, b| b.at.total_cmp(&a.at));
    out.truncate(MOST);
    out
}

/// One journal entry of systemd-oomd killing a unit: the unit, whether it is
/// the user manager's, and when.
type Kill = (String, bool, f64);

/// The units in `journalctl -o json` lines. The system manager names its
/// unit in `UNIT`, a user's in `USER_UNIT`.
pub fn parse_oomd(lines: &str) -> Vec<Kill> {
    lines
        .lines()
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            let text = |k: &str| v.get(k)?.as_str();
            let at = text("__REALTIME_TIMESTAMP")?.parse::<f64>().ok()? / 1e6;
            let (unit, user) = match (text("USER_UNIT"), text("UNIT")) {
                (Some(u), _) => (u, true),
                (None, u) => (u?, false),
            };
            Some((crate::printable(unit), user, at))
        })
        .collect()
}

/// Kills in the ten minutes before `now` by unit, newest first.
pub fn kills(entries: &[Kill], now: f64) -> Vec<OomdKill> {
    let mut out: Vec<OomdKill> = vec![];
    for (unit, user, at) in entries.iter().filter(|(_, _, at)| now - at <= OOMD_FOR) {
        match out.iter_mut().find(|k| k.unit == *unit && k.user == *user) {
            Some(k) => {
                k.times += 1;
                k.at = k.at.max(*at);
            }
            None => out.push(OomdKill {
                unit: unit.clone(),
                user: *user,
                at: *at,
                times: 1,
            }),
        }
    }
    out.sort_by(|a, b| b.at.total_cmp(&a.at));
    out.truncate(MOST);
    out
}

/// What `program` prints, or `None` when it is not there, failed or did not
/// answer. Asked quietly, both exit 1 and say nothing at all when nothing matches.
fn ask(program: &str, args: &[&str]) -> Option<String> {
    let out = output_within(Command::new(program).args(args), DEADLINE).ok()?;
    let nothing = out.status.code() == Some(1) && out.stdout.is_empty() && out.stderr.is_empty();
    (out.status.success() || nothing).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Default)]
pub struct Watcher {
    dumps: Job<Vec<Dump>>,
    oomd: Job<Vec<Kill>>,
}

impl Watcher {
    pub fn sample(
        &mut self,
        ignore: &[String],
        ignore_cgroups: &[String],
        now: f64,
    ) -> (Vec<OomdKill>, Vec<Crash>) {
        if !cfg!(target_os = "linux") {
            return Default::default();
        }
        let dumps = self.dumps.poll(EVERY, || {
            let jargs = [
                "-q",
                "--no-pager",
                "-o",
                "json",
                "--since=-24h",
                COREDUMP_MSG,
                "--output-fields=COREDUMP_TIMESTAMP,COREDUMP_PID,COREDUMP_SIGNAL,COREDUMP_CODE,COREDUMP_EXE,COREDUMP_CGROUP",
            ];
            if let Some(out) = ask("journalctl", &jargs) {
                return Some(parse_journal_dumps(&out));
            }
            let args = ["list", "--json=short", "-q", "--no-pager", "--since=-24h"];
            parse_dumps(&ask("coredumpctl", &args)?)
        });
        let entries = self.oomd.poll(EVERY, || {
            let args = [
                "-q",
                "--no-pager",
                "-o",
                "json",
                "--since=-10min",
                OOMD_KILL,
            ];
            Some(parse_oomd(&ask("journalctl", &args)?))
        });
        (
            kills(&entries, now),
            crashes(&dumps, ignore, ignore_cgroups, now),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From `coredumpctl list --json=short` of systemd 263.
    const DUMPS: &str = r#"[{"id":null,"time":1793972498996036,"pid":833,"uid":1000,"gid":1000,"sig":6,"corefile":"missing","exe":"/usr/bin/sway-audio-idle-inhibit","size":null},{"id":null,"time":1793977023388015,"pid":828,"uid":1000,"gid":1000,"sig":6,"corefile":"missing","exe":"/usr/bin/awww-daemon","size":null},{"id":null,"time":1793977023850064,"pid":775,"uid":1000,"gid":1000,"sig":11,"corefile":"missing","exe":"/usr/bin/Hyprland","size":null},{"id":null,"time":1793977251352076,"pid":795834,"uid":1000,"gid":1000,"sig":6,"corefile":"present","exe":"/usr/bin/sway-audio-idle-inhibit","size":51200}]"#;

    #[test]
    fn crashes_fold_by_program_and_leave_out_the_expected() {
        let dumps = parse_dumps(DUMPS).unwrap();
        let now = 1_793_977_300.0;
        let c = crashes(&dumps, &[], &[], now);
        assert_eq!(c.len(), 3);
        assert_eq!((c[0].name(), c[0].times), ("sway-audio-idle-inhibit", 2));
        assert_eq!((c[0].pid, c[0].signal_name()), (795834, "SIGABRT".into()));
        assert_eq!((c[1].name(), c[1].signal), ("Hyprland", 11));
        // A day later only the ones less than a day old are left.
        assert_eq!(crashes(&dumps, &[], &[], now + 86_400.0 - 60.0).len(), 1);
        assert_eq!(crashes(&dumps, &["/usr/bin/*".into()], &[], now), []);

        // The defaults leave out scratch space and Cargo's builds, and a
        // resource limit is not a crash.
        let mk = |exe: &str, sig| Dump {
            time: 1_793_977_000_000_000,
            pid: 1,
            sig,
            code: None,
            exe: Some(exe.into()),
            cgroup: None,
        };
        let dev = [
            mk("/tmp/x/run", 11),
            mk("/scratch/godot/Godot_v4.7.2-stable_mono_linux.x86_64", 6),
            mk("/home/a/Sites/app/target/release/app", 11),
            mk("/usr/bin/python3.14", 24),
            mk("/usr/bin/blender", 11),
        ];
        let ignore = crate::config::HealthConfig::default().ignore_coredumps;
        let c = crashes(&dev, &ignore, &[], now);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].exe, "/usr/bin/blender");
        // Nothing dumped core: coredumpctl prints nothing at all.
        assert_eq!(parse_dumps("\n"), Some(vec![]));
        assert_eq!(parse_dumps("[{"), None);
        // systemd did not record the program.
        assert_eq!(parse_dumps(r#"[{"exe":null}]"#).unwrap()[0].exe, None);
    }

    #[test]
    fn journal_dumps_filter_si_user_and_cgroups() {
        let lines = r#"{"COREDUMP_TIMESTAMP":"1793977000000000","COREDUMP_PID":"10","COREDUMP_SIGNAL":"11","COREDUMP_CODE":"0","COREDUMP_EXE":"/usr/bin/bash","COREDUMP_CGROUP":"/user.slice/app.slice/term.scope"}
{"COREDUMP_TIMESTAMP":"1793977001000000","COREDUMP_PID":"11","COREDUMP_SIGNAL":"6","COREDUMP_CODE":"-6","COREDUMP_EXE":"/usr/bin/sway","COREDUMP_CGROUP":"/user.slice/app-t3code-agents.slice/t3.scope"}
{"__REALTIME_TIMESTAMP":"1793977002000000","COREDUMP_PID":"12","COREDUMP_SIGNAL":"11","COREDUMP_CODE":"1","COREDUMP_EXE":"/usr/bin/blender","COREDUMP_CGROUP":"/user.slice/app.slice/blender.scope"}
{"COREDUMP_TIMESTAMP":"1793977003000000","COREDUMP_PID":"13","COREDUMP_SIGNAL":"6","COREDUMP_CODE":"-6","COREDUMP_EXE":"/usr/share/dotnet/csc","COREDUMP_CGROUP":"/user.slice/app.slice/switchyard-build.service"}
not json
"#;
        let dumps = parse_journal_dumps(lines);
        assert_eq!(dumps.len(), 4);
        assert_eq!(dumps[0].code, Some(0));
        assert_eq!(dumps[1].code, Some(-6));
        assert_eq!(dumps[2].time, 1_793_977_002_000_000);
        assert_eq!(dumps[2].code, Some(1));

        let now = 1_793_977_100.0;
        let c = crashes(&dumps, &[], &["*app-t3code-agents.slice*".into()], now);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].exe, "/usr/share/dotnet/csc");
        assert_eq!(c[1].exe, "/usr/bin/blender");
    }

    #[test]
    fn stars_stand_for_anything() {
        for (p, t, want) in [
            ("/tmp/*", "/tmp/a/b", true),
            ("/tmp/*", "/var/tmp/a", false),
            ("*/target/*", "/home/a/target/debug/deps/x-1f", true),
            ("*/target/*", "/usr/bin/target", false),
            ("*ab", "aab", true),
            ("*a*b", "acbd", false),
            ("/usr/bin/x", "/usr/bin/x", true),
            ("/usr/bin/x", "/usr/bin/xy", false),
            ("*", "", true),
        ] {
            assert_eq!(glob(p, t), want, "{p} {t}");
        }
    }

    #[test]
    fn oomd_kills_name_their_unit() {
        // The fields systemd 263's managers log for a unit message (taken
        // from its kernel OOM twin), with systemd-oomd's message id.
        let lines = r#"{"CODE_FUNC":"unit_check_oomd_kill","_PID":"1","PRIORITY":"5","MESSAGE_ID":"d989611b15e44c9dbf31e3c81256e4ed","__REALTIME_TIMESTAMP":"1798393859951359","_SYSTEMD_CGROUP":"/init.scope","UNIT":"build.slice","_SYSTEMD_UNIT":"init.scope","MESSAGE":"build.slice: systemd-oomd killed 3 process(es) in this unit."}
{"CODE_FUNC":"unit_check_oomd_kill","_PID":"900","PRIORITY":"5","MESSAGE_ID":"d989611b15e44c9dbf31e3c81256e4ed","__REALTIME_TIMESTAMP":"1798393900000000","_SYSTEMD_UNIT":"user@1000.service","USER_UNIT":"app-com.google.Chrome-910.scope","MESSAGE":"app-com.google.Chrome-910.scope: systemd-oomd killed 41 process(es) in this unit."}
{"MESSAGE_ID":"d989611b15e44c9dbf31e3c81256e4ed","__REALTIME_TIMESTAMP":"1798393910000000","USER_UNIT":"app-com.google.Chrome-910.scope"}
not json
"#;
        let k = kills(&parse_oomd(lines), 1_798_394_000.0);
        assert_eq!(k.len(), 2);
        assert_eq!(k[0].unit, "app-com.google.Chrome-910.scope");
        assert_eq!((k[0].user, k[0].times, k[0].at), (true, 2, 1_798_393_910.0));
        assert_eq!((k[1].unit.as_str(), k[1].user), ("build.slice", false));
        // Ten minutes on, they are no longer news.
        assert_eq!(kills(&parse_oomd(lines), 1_798_394_600.0), []);
    }
}
