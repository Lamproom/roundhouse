//! Where Roundhouse keeps things. Every location can be moved with an
//! environment variable, which tests and development builds use to stay away
//! from an installed copy.

use std::io::Write;
use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Expands a leading `~`.
pub fn expand(s: &str) -> PathBuf {
    let s = s.trim();
    if s == "~" {
        home()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(s)
    }
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn xdg_config() -> PathBuf {
    env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config"))
}

pub fn config_dir() -> PathBuf {
    if let Some(d) = env_dir("ROUNDHOUSE_CONFIG_DIR") {
        return d;
    }
    if cfg!(windows) {
        return env_dir("APPDATA")
            .unwrap_or_else(|| home().join("AppData/Roaming"))
            .join("roundhouse");
    }
    xdg_config().join("roundhouse")
}

pub fn state_dir() -> PathBuf {
    if let Some(d) = env_dir("ROUNDHOUSE_STATE_DIR") {
        return d;
    }
    if cfg!(windows) {
        return env_dir("LOCALAPPDATA")
            .unwrap_or_else(|| home().join("AppData/Local"))
            .join("roundhouse");
    }
    env_dir("XDG_STATE_HOME")
        .unwrap_or_else(|| home().join(".local/state"))
        .join("roundhouse")
}

/// Downloads kept between checks (the security lists).
pub fn cache_dir() -> PathBuf {
    if let Some(d) = env_dir("ROUNDHOUSE_CACHE_DIR") {
        return d;
    }
    if cfg!(windows) {
        return state_dir().join("cache");
    }
    env_dir("XDG_CACHE_HOME")
        .unwrap_or_else(|| home().join(".cache"))
        .join("roundhouse")
}

/// Per-user directory for the socket, shared by the daemon, bar module and
/// drawer.
pub fn runtime_dir() -> PathBuf {
    if let Some(d) = env_dir("ROUNDHOUSE_RUNTIME_DIR") {
        return d;
    }
    // `$XDG_RUNTIME_DIR/roundhouse`, or a per-user directory under `$TMPDIR`.
    #[cfg(unix)]
    {
        if let Some(d) = env_dir("XDG_RUNTIME_DIR") {
            return d.join("roundhouse");
        }
        let base = env_dir("TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join(format!("roundhouse-{}", unsafe { libc::getuid() }))
    }
    #[cfg(not(unix))]
    {
        env_dir("LOCALAPPDATA")
            .unwrap_or_else(|| home().join("AppData/Local"))
            .join("roundhouse")
            .join("run")
    }
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("rh.sock")
}

/// Held (flock) by the running daemon, so two daemons started at once (two
/// bar modules after an upgrade) cannot both bind the socket.
pub fn lock_path() -> PathBuf {
    runtime_dir().join("daemon.lock")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

/// The user's stylesheet for Roundhouse's drawer, loaded over the shared
/// drawer look and `~/.config/bar-anchor/style.css`.
pub fn style_file() -> PathBuf {
    config_dir().join("style.css")
}

/// The recording session, kept so it survives a daemon restart.
pub fn session_file() -> PathBuf {
    state_dir().join("session.json")
}

/// Acknowledged reasons, kept so they survive a daemon restart.
pub fn acks_file() -> PathBuf {
    state_dir().join("acks.json")
}

/// What the last `rh updates check` found.
pub fn updates_file() -> PathBuf {
    state_dir().join("updates.json")
}

/// What the last `rh smart check` read from the drives.
pub fn smart_file() -> PathBuf {
    state_dir().join("smart.json")
}

/// Persisted daily SMART TBW/wear/temperature history.
pub fn smart_history_file() -> PathBuf {
    state_dir().join("smart-history.json")
}

/// Persisted rolling 7-day per-cgroup I/O write totals.
pub fn io_totals_file() -> PathBuf {
    state_dir().join("io-totals.json")
}

/// Persisted daily directory and child growth history.
pub fn storage_growth_file() -> PathBuf {
    state_dir().join("storage-growth.json")
}

/// Control socket for the single-instance Tier 5 Open Mode window.
pub fn window_socket_path() -> PathBuf {
    runtime_dir().join("window.sock")
}

/// Lock file for the single-instance Tier 5 Open Mode window.
pub fn window_lock_path() -> PathBuf {
    runtime_dir().join("window.lock")
}

/// The home trash, where the desktop's file managers put things.
pub fn trash_dir() -> PathBuf {
    env_dir("XDG_DATA_HOME")
        .unwrap_or_else(|| home().join(".local/share"))
        .join("Trash")
}

/// Where pacman keeps the packages it downloaded.
pub const PACMAN_CACHE: &str = "/var/cache/pacman/pkg";

/// The update run under way, or the last one.
pub fn run_file() -> PathBuf {
    state_dir().join("update-run.json")
}

/// Every update run that ended, one JSON line each.
pub fn runs_file() -> PathBuf {
    state_dir().join("update-runs.jsonl")
}

/// What each recent update run printed.
pub fn run_logs() -> PathBuf {
    state_dir().join("update-logs")
}

/// `rh`: next to this program, else on `PATH`.
pub fn rh() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    exe()
        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
        .into_iter()
        .chain(std::env::split_paths(&path))
        .map(|d| d.join("rh"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("rh"))
}

pub fn board_log() -> PathBuf {
    state_dir().join("board.log")
}

pub fn daemon_log() -> PathBuf {
    state_dir().join("daemon.log")
}

/// Waybar's config directory.
pub fn waybar_dir() -> PathBuf {
    xdg_config().join("waybar")
}

/// Linux names a running program's replaced binary `<path> (deleted)`.
const DELETED: &str = " (deleted)";

/// A program path as `/proc/self/exe` reports it, without the ` (deleted)`
/// Linux adds once the file was replaced, and whether it was.
pub fn split_deleted(p: &std::path::Path) -> (PathBuf, bool) {
    let s = p.to_string_lossy();
    match s.strip_suffix(DELETED) {
        Some(rest) => (PathBuf::from(rest), true),
        None => (p.to_path_buf(), false),
    }
}

/// The drawer: `ROUNDHOUSE_BOARD` when set (tests point it at a stand-in),
/// else the one installed next to `rh`, else the one on `PATH`.
pub fn board() -> Option<PathBuf> {
    if let Some(b) = env_dir("ROUNDHOUSE_BOARD") {
        return Some(b);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    exe()
        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
        .into_iter()
        .chain(std::env::split_paths(&path))
        .map(|d| d.join("rh-board"))
        .find(|p| p.is_file())
}

/// This program's installed path, still right after an upgrade replaced
/// the file (`current_exe` then ends in ` (deleted)`).
pub fn exe() -> Option<PathBuf> {
    std::env::current_exe().ok().map(|p| split_deleted(&p).0)
}

fn is_deleted(p: &std::path::Path) -> bool {
    p.as_os_str()
        .as_encoded_bytes()
        .ends_with(DELETED.as_bytes())
}

/// The binary this process runs was replaced on disk: an upgrade installed
/// a new one, and this process is the old code. Always false where there is
/// no `/proc`.
pub fn exe_replaced() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut buf = [0u8; 512];
        // SAFETY: valid NUL-terminated path and writable buffer of `buf.len()` bytes.
        let n = unsafe {
            libc::readlink(
                c"/proc/self/exe".as_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
            )
        };
        if n > 0 {
            let n = n as usize;
            if n < buf.len() {
                return buf[..n].ends_with(DELETED.as_bytes());
            }
        } else if n < 0 {
            return false;
        }
    }
    std::fs::read_link("/proc/self/exe").is_ok_and(|p| is_deleted(&p))
}

/// Creates a state directory with mode `0700` on Unix.
pub fn ensure_state_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Ok(m) = std::fs::metadata(dir) {
            if m.is_dir() && (m.permissions().mode() & 0o777) == 0o700 {
                return Ok(());
            }
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Opens a state or log file for appending with mode `0600` on Unix, creating
/// its parent directory with mode `0700`.
pub fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        ensure_state_dir(dir)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(f)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    }
}

/// Atomically writes `bytes` to `path` via a sibling temporary file with mode
/// `0600` (and parent `0700`) on Unix.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_private_with(path, |f| f.write_all(bytes))
}

/// Atomically writes to `path` using `f`, via a sibling temporary file with
/// mode `0600` (and parent `0700`) on Unix.
pub fn write_private_with(
    path: &Path,
    f: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        ensure_state_dir(dir)?;
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("new.{}.{seq}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file
        };
        #[cfg(not(unix))]
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f(&mut file)?;
        file.flush()
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn replaced_binaries() {
        assert_eq!(
            split_deleted(Path::new("/home/n/.local/bin/rh (deleted)")),
            (PathBuf::from("/home/n/.local/bin/rh"), true)
        );
        assert_eq!(
            split_deleted(Path::new("/usr/bin/rh")),
            (PathBuf::from("/usr/bin/rh"), false)
        );
        // Only a trailing marker counts.
        assert_eq!(
            split_deleted(Path::new("/opt/rh (deleted)/rh")),
            (PathBuf::from("/opt/rh (deleted)/rh"), false)
        );
        // The test binary itself was not replaced.
        assert!(!exe_replaced());
        assert!(exe().is_some_and(|e| !e.to_string_lossy().ends_with(DELETED)));
    }

    #[cfg(unix)]
    #[test]
    fn private_state_files_restrict_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("rh-paths-priv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("state");
        let p1 = state.join("acks.json");
        write_private(&p1, b"[]").unwrap();
        let dir_mode = std::fs::metadata(&state).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let p2 = state.join("history.jsonl");
        let mut f = open_private_append(&p2).unwrap();
        f.write_all(b"{}\n").unwrap();
        assert_eq!(
            std::fs::metadata(&p2).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
