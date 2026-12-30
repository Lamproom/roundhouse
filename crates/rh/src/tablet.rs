//! Whether Tablet is here. Tablet watches the network for a living and raises
//! link speeds and a missing default route itself, so while its daemon
//! answers, Roundhouse only shows those two.

use crate::daemon::Shared;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const EVERY: Duration = Duration::from_secs(30);
/// Asked again this soon after a miss: one is an upgrade, two are an absence.
const AGAIN: Duration = Duration::from_secs(5);
const DEADLINE: Duration = Duration::from_secs(1);

/// Tablet's socket, or none in an isolated run, which never asks the
/// desktop's own Tablet.
fn socket() -> Option<PathBuf> {
    let dir = |v: &str| {
        std::env::var_os(v)
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
    };
    if let Some(d) = dir("TABLET_RUNTIME_DIR") {
        return Some(d.join("tablet.sock"));
    }
    if dir("ROUNDHOUSE_RUNTIME_DIR").is_some() {
        return None;
    }
    Some(dir("XDG_RUNTIME_DIR")?.join("tablet/tablet.sock"))
}

fn answers(sock: &Path) -> bool {
    let ask = || -> std::io::Result<bool> {
        let mut s = UnixStream::connect(sock)?;
        s.set_read_timeout(Some(DEADLINE))?;
        s.set_write_timeout(Some(DEADLINE))?;
        s.write_all(b"{\"cmd\":\"ping\"}\n")?;
        let mut line = String::new();
        BufReader::new(std::io::Read::take(s, 64 * 1024)).read_line(&mut line)?;
        let v: serde_json::Value = serde_json::from_str(&line)?;
        Ok(v["ok"] == true)
    };
    ask().unwrap_or(false)
}

/// Follows whether Tablet answers, into `State::tablet`.
pub fn watch(shared: Shared) {
    let Some(sock) = socket() else { return };
    let mut misses = 0u32;
    loop {
        misses = if answers(&sock) { 0 } else { misses + 1 };
        let here = match misses {
            0 => Some(true),
            1 => None,
            _ => Some(false),
        };
        if let Some(here) = here {
            let mut st = shared.state.lock().unwrap();
            if st.tablet != here {
                st.tablet = here;
                st.wake = true;
                shared.sampler_cv.notify_all();
            }
        }
        std::thread::sleep(if misses == 1 { AGAIN } else { EVERY });
    }
}
