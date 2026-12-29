//! Mtime-cached reader for `lamproom-session`'s `boot-timeline.json`.
//! Zero subprocesses; returns `None` when not present or unreadable.

use crate::model::BootTimeline;
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Debug, Default)]
pub struct Reader {
    path: Option<PathBuf>,
    seen: Option<SystemTime>,
    cached: Option<BootTimeline>,
}

impl Reader {
    pub fn new() -> Self {
        let path = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(|d| PathBuf::from(d).join("lamproom").join("boot-timeline.json"));
        Self::at(path)
    }

    pub fn at(path: Option<PathBuf>) -> Self {
        Self {
            path,
            seen: None,
            cached: None,
        }
    }

    pub fn sample(&mut self) -> Option<BootTimeline> {
        let path = self.path.as_deref()?;
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if mtime.is_none() {
            self.seen = None;
            self.cached = None;
            return None;
        }
        if mtime != self.seen {
            self.seen = mtime;
            self.cached = std::fs::read_to_string(path)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok());
        }
        self.cached.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_caches_boot_timeline_json() {
        let dir = std::env::temp_dir().join(format!("rh-session-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("boot-timeline.json");

        let mut reader = Reader::at(Some(file.clone()));
        assert!(reader.sample().is_none());

        std::fs::write(
            &file,
            r#"{
              "version": 1,
              "session_id": "s1",
              "profile": "desk",
              "compositor": "niri",
              "started_epoch_ms": 1000,
              "total_ms": 1234,
              "spans": [
                {"stage": 2, "name": "gantry.service", "readiness": "socket", "start_ms": 500, "duration_ms": 400, "status": "ok"}
              ]
            }"#,
        )
        .unwrap();
        let tl = reader.sample().expect("timeline should parse");
        assert_eq!(tl.profile, "desk");
        assert_eq!(tl.compositor, "niri");
        assert_eq!(tl.total_ms, 1234);
        assert_eq!(tl.spans.len(), 1);
        assert_eq!(tl.spans[0].name, "gantry.service");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
