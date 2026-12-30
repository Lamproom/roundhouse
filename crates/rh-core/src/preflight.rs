//! Maintenance preflight evaluation before starting a system upgrade.

use crate::model::Snapshot;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MIN_RAM_PASS_BYTES: u64 = 4u64 << 30;
const MIN_RAM_WARN_BYTES: u64 = 2u64 << 30;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Block,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct PreflightCheck {
    pub id: String,
    pub label: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct MaintenancePreflight {
    pub ready: bool,
    pub blockers: usize,
    pub warnings: usize,
    pub checks: Vec<PreflightCheck>,
    pub checked_at: f64,
}

fn session_items(session_json: Option<&Value>, key: &str, source: &str) -> Vec<String> {
    let Some(arr) = session_json
        .and_then(|v| v.get(key))
        .and_then(Value::as_array)
    else {
        return vec![];
    };
    arr.iter()
        .filter(|e| e.get("source").and_then(Value::as_str) == Some(source))
        .filter_map(|e| {
            e.get("message")
                .and_then(Value::as_str)
                .map(crate::printable)
        })
        .collect()
}

/// Evaluates maintenance readiness from a Roundhouse snapshot and an optional
/// `lamproom session preflight --action reboot --json` payload.
pub fn evaluate_preflight(
    snap: &Snapshot,
    session_preflight: Option<&Value>,
    now: f64,
) -> MaintenancePreflight {
    let mut checks = Vec::with_capacity(8);
    let needs_reboot =
        snap.updates.reboot.is_some() || snap.updates.pending.iter().any(|u| u.reboot);

    // 1. Free RAM.
    let mem = &snap.machine.memory;
    checks.push(if mem.total == 0 {
        PreflightCheck {
            id: "memory".into(),
            label: "Free memory".into(),
            status: CheckStatus::Unknown,
            detail: "memory reading unavailable".into(),
        }
    } else if mem.available < MIN_RAM_WARN_BYTES {
        PreflightCheck {
            id: "memory".into(),
            label: "Free memory".into(),
            status: CheckStatus::Block,
            detail: format!(
                "only {} free (need at least 2 GiB)",
                crate::human(mem.available)
            ),
        }
    } else if mem.available < MIN_RAM_PASS_BYTES {
        PreflightCheck {
            id: "memory".into(),
            label: "Free memory".into(),
            status: CheckStatus::Warn,
            detail: format!(
                "{} free (tight for initramfs/AUR builds)",
                crate::human(mem.available)
            ),
        }
    } else {
        PreflightCheck {
            id: "memory".into(),
            label: "Free memory".into(),
            status: CheckStatus::Pass,
            detail: format!(
                "{} available of {}",
                crate::human(mem.available),
                crate::human(mem.total)
            ),
        }
    });

    // 2. Switchyard builds.
    let sy_blockers = session_items(session_preflight, "blockers", "switchyard");
    let sy_warnings = session_items(session_preflight, "warnings", "switchyard");
    let snap_job = snap.job();
    if !sy_blockers.is_empty() {
        checks.push(PreflightCheck {
            id: "switchyard".into(),
            label: "Switchyard builds".into(),
            status: if needs_reboot {
                CheckStatus::Block
            } else {
                CheckStatus::Warn
            },
            detail: sy_blockers.join("; "),
        });
    } else if let Some(job) = snap_job {
        checks.push(PreflightCheck {
            id: "switchyard".into(),
            label: "Switchyard builds".into(),
            status: if needs_reboot {
                CheckStatus::Block
            } else {
                CheckStatus::Warn
            },
            detail: format!("{job} is running"),
        });
    } else if !sy_warnings.is_empty() {
        checks.push(PreflightCheck {
            id: "switchyard".into(),
            label: "Switchyard builds".into(),
            status: CheckStatus::Warn,
            detail: sy_warnings.join("; "),
        });
    } else {
        checks.push(PreflightCheck {
            id: "switchyard".into(),
            label: "Switchyard builds".into(),
            status: CheckStatus::Pass,
            detail: "no active Switchyard builds".into(),
        });
    }

    // 3. Logbook recording.
    let lb_blockers = session_items(session_preflight, "blockers", "logbook");
    checks.push(if !lb_blockers.is_empty() {
        PreflightCheck {
            id: "logbook".into(),
            label: "Logbook recording".into(),
            status: CheckStatus::Block,
            detail: lb_blockers.join("; "),
        }
    } else if session_preflight.is_some() {
        PreflightCheck {
            id: "logbook".into(),
            label: "Logbook recording".into(),
            status: CheckStatus::Pass,
            detail: "not recording".into(),
        }
    } else {
        PreflightCheck {
            id: "logbook".into(),
            label: "Logbook recording".into(),
            status: CheckStatus::Unknown,
            detail: "lamproom preflight unavailable".into(),
        }
    });

    // 4. Coupler flushing drives.
    let cp_blockers = session_items(session_preflight, "blockers", "coupler");
    let cp_warnings = session_items(session_preflight, "warnings", "coupler");
    checks.push(if !cp_blockers.is_empty() {
        PreflightCheck {
            id: "coupler".into(),
            label: "Removable drives".into(),
            status: CheckStatus::Block,
            detail: cp_blockers.join("; "),
        }
    } else if !cp_warnings.is_empty() {
        PreflightCheck {
            id: "coupler".into(),
            label: "Removable drives".into(),
            status: CheckStatus::Warn,
            detail: cp_warnings.join("; "),
        }
    } else if session_preflight.is_some() {
        PreflightCheck {
            id: "coupler".into(),
            label: "Removable drives".into(),
            status: CheckStatus::Pass,
            detail: "no drives flushing writes".into(),
        }
    } else {
        PreflightCheck {
            id: "coupler".into(),
            label: "Removable drives".into(),
            status: CheckStatus::Unknown,
            detail: "lamproom preflight unavailable".into(),
        }
    });

    // 5. Active Roundhouse update run.
    checks.push(
        if let Some(run) = snap.updates.run.as_ref().filter(|r| r.state.live()) {
            PreflightCheck {
                id: "update_run".into(),
                label: "Active update".into(),
                status: CheckStatus::Block,
                detail: run.text(now),
            }
        } else {
            PreflightCheck {
                id: "update_run".into(),
                label: "Active update".into(),
                status: CheckStatus::Pass,
                detail: "no update run in progress".into(),
            }
        },
    );

    // 6. Snapper baseline and /boot headroom.
    checks.push(match &snap.snapshots {
        Some(snaps) => {
            let readable = snaps.configs.iter().filter(|c| c.count.is_some()).count();
            let total_cfgs = snaps.configs.len();
            if let Some(lim) = &snaps.limine {
                if lim.total > 0 {
                    let pct = lim.used as f32 / lim.total as f32 * 100.0;
                    let status = if pct >= lim.limit {
                        CheckStatus::Block
                    } else if pct >= lim.limit - 10.0 {
                        CheckStatus::Warn
                    } else {
                        CheckStatus::Pass
                    };
                    PreflightCheck {
                        id: "boot_snapper".into(),
                        label: "Snapper and /boot".into(),
                        status,
                        detail: format!(
                            "{} at {pct:.1}% (limit {:.0}%), {readable}/{total_cfgs} configs readable",
                            lim.boot, lim.limit
                        ),
                    }
                } else {
                    PreflightCheck {
                        id: "boot_snapper".into(),
                        label: "Snapper and /boot".into(),
                        status: CheckStatus::Warn,
                        detail: format!("{} is not mounted ({readable}/{total_cfgs} configs readable)", lim.boot),
                    }
                }
            } else {
                PreflightCheck {
                    id: "boot_snapper".into(),
                    label: "Snapper and /boot".into(),
                    status: if readable > 0 {
                        CheckStatus::Pass
                    } else {
                        CheckStatus::Warn
                    },
                    detail: format!("{readable}/{total_cfgs} Snapper configs readable"),
                }
            }
        }
        None => PreflightCheck {
            id: "boot_snapper".into(),
            label: "Snapper and /boot".into(),
            status: CheckStatus::Unknown,
            detail: "no Snapper or limine-snapper-sync config found".into(),
        },
    });

    // 7. Arch news and .pacnew merges.
    let news_n = snap.updates.news.len();
    let merge_n = snap.updates.merge.len();
    checks.push(if news_n > 0 || merge_n > 0 {
        let mut parts = vec![];
        if news_n > 0 {
            parts.push(format!("{news_n} Arch news item(s)"));
        }
        if merge_n > 0 {
            parts.push(format!("{merge_n} config file(s) to merge"));
        }
        PreflightCheck {
            id: "news_merge".into(),
            label: "News and merges".into(),
            status: CheckStatus::Warn,
            detail: parts.join(", "),
        }
    } else {
        PreflightCheck {
            id: "news_merge".into(),
            label: "News and merges".into(),
            status: CheckStatus::Pass,
            detail: "no unread Arch news or .pacnew files".into(),
        }
    });

    // 8. Pending reboot.
    checks.push(if let Some(r) = &snap.updates.reboot {
        PreflightCheck {
            id: "reboot".into(),
            label: "Reboot status".into(),
            status: CheckStatus::Warn,
            detail: r.text(),
        }
    } else {
        PreflightCheck {
            id: "reboot".into(),
            label: "Reboot status".into(),
            status: CheckStatus::Pass,
            detail: "running kernel and driver match disk".into(),
        }
    });

    let blockers = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Block)
        .count();
    let warnings = checks
        .iter()
        .filter(|c| c.status == CheckStatus::Warn)
        .count();
    MaintenancePreflight {
        ready: blockers == 0,
        blockers,
        warnings,
        checks,
        checked_at: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LimineSync, SnapperConfig, Snapshots, Update};
    use serde_json::json;

    #[test]
    fn evaluates_blockers_and_warnings_accurately() {
        let mut s = Snapshot::default();
        s.machine.memory.total = 64u64 << 30;
        s.machine.memory.available = 40u64 << 30;
        s.snapshots = Some(Snapshots {
            configs: vec![SnapperConfig {
                name: "root".into(),
                count: Some(12),
                ..Default::default()
            }],
            limine: Some(LimineSync {
                boot: "/boot".into(),
                total: 200,
                used: 40,
                limit: 85.0,
                ..Default::default()
            }),
        });
        let clean = evaluate_preflight(
            &s,
            Some(&json!({"ok": true, "blockers": [], "warnings": []})),
            100.0,
        );
        assert!(clean.ready);
        assert_eq!((clean.blockers, clean.warnings), (0, 0));

        s.updates.pending.push(Update {
            name: "linux".into(),
            reboot: true,
            ..Default::default()
        });
        s.machine.memory.available = 1u64 << 30;
        s.snapshots.as_mut().unwrap().limine.as_mut().unwrap().used = 180;
        let session = json!({
            "ok": false,
            "blockers": [
                {"source": "switchyard", "message": "plos build is running"},
                {"source": "logbook", "message": "recording active"},
                {"source": "coupler", "message": "1 removable drive flushing"}
            ],
            "warnings": []
        });
        let blocked = evaluate_preflight(&s, Some(&session), 100.0);
        assert!(!blocked.ready);
        assert_eq!(blocked.blockers, 5);
    }
}
