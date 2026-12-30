//! The daemon's local socket: a Unix socket only the user can open.
//!
//! macOS works the same way. Windows support (a token-guarded localhost port)
//! lands with the tray app.

#[cfg(unix)]
use anyhow::Context;
use anyhow::{anyhow, Result};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;

#[cfg(unix)]
pub type Stream = std::os::unix::net::UnixStream;

/// Verifies that a runtime directory is a real directory (not a symlink),
/// owned by the current effective user, and inaccessible to other users.
#[cfg(unix)]
fn verify_runtime_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("inspecting runtime directory {}", dir.display()))?;
    if !meta.file_type().is_dir() {
        return Err(anyhow!(
            "runtime directory {} is not a real directory",
            dir.display()
        ));
    }
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(anyhow!(
            "runtime directory {} is owned by uid {}, expected {euid}",
            dir.display(),
            meta.uid()
        ));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(anyhow!(
            "runtime directory {} has mode {:04o}; expected 0700",
            dir.display(),
            meta.mode() & 0o7777
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub fn connect_to(path: &Path, timeout: Option<Duration>) -> Result<Stream> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        verify_runtime_dir(dir)?;
    }
    let s = Stream::connect(path).with_context(|| format!("cannot reach {}", path.display()))?;
    if timeout.is_some() {
        s.set_read_timeout(timeout)?;
        s.set_write_timeout(timeout)?;
    }
    Ok(s)
}

#[cfg(not(unix))]
pub fn connect_to(path: &Path, _timeout: Option<Duration>) -> Result<std::net::TcpStream> {
    Err(anyhow!(
        "{}: the Roundhouse daemon does not run on this platform yet",
        path.display()
    ))
}

/// Connects to the Roundhouse daemon.
#[cfg(unix)]
pub fn connect() -> Result<Stream> {
    let path = crate::paths::socket_path();
    connect_to(&path, None).map_err(|_| {
        anyhow!(
            "cannot reach the Roundhouse daemon at {} (start it with `rh daemon`)",
            path.display()
        )
    })
}

#[cfg(not(unix))]
pub fn connect() -> Result<std::net::TcpStream> {
    connect_to(&crate::paths::socket_path(), None)
}

pub fn daemon_alive() -> bool {
    connect().is_ok()
}

/// Another daemon holds the lock or the socket. Not a failure: `rh daemon`
/// exits with [`ALREADY_RUNNING`] so a systemd unit does not keep restarting
/// it.
#[derive(Debug)]
pub struct AlreadyRunning(pub std::path::PathBuf);

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a Roundhouse daemon is already running ({})",
            self.0.display()
        )
    }
}

impl std::error::Error for AlreadyRunning {}

/// The exit status of a daemon that found another one running (EX_TEMPFAIL);
/// `packaging/systemd/roundhouse.service` names it in
/// `RestartPreventExitStatus`.
pub const ALREADY_RUNNING: i32 = 75;

#[cfg(unix)]
pub struct Listener {
    inner: std::os::unix::net::UnixListener,
    path: PathBuf,
    dev: u64,
    ino: u64,
    /// Held for the daemon's lifetime; the kernel drops the lock if it dies.
    _lock: std::fs::File,
}

#[cfg(unix)]
pub fn owns_socket(path: &Path, dev: u64, ino: u64) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.dev() == dev && m.ino() == ino)
}

#[cfg(unix)]
pub fn remove_owned_socket() {
    use std::sync::atomic::Ordering;
    if !SOCKET_SET.load(Ordering::Acquire) {
        return;
    }
    let path = crate::paths::socket_path();
    if owns_socket(
        &path,
        SOCKET_DEV.load(Ordering::Relaxed),
        SOCKET_INO.load(Ordering::Relaxed),
    ) {
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(unix)]
impl Listener {
    pub fn bind() -> Result<Listener> {
        Self::bind_in(&crate::paths::runtime_dir())
    }

    pub fn bind_in(dir: &Path) -> Result<Listener> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
        use std::sync::atomic::Ordering;

        match std::fs::symlink_metadata(dir) {
            Ok(m) => {
                if !m.file_type().is_dir() {
                    return Err(anyhow!(
                        "runtime directory {} is not a real directory",
                        dir.display()
                    ));
                }
                // SAFETY: geteuid has no preconditions.
                let euid = unsafe { libc::geteuid() };
                if m.uid() != euid {
                    return Err(anyhow!(
                        "runtime directory {} is owned by uid {}, expected {euid}",
                        dir.display(),
                        m.uid()
                    ));
                }
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("setting permissions on {}", dir.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(dir)
                    .with_context(|| format!("creating runtime directory {}", dir.display()))?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("setting permissions on {}", dir.display()))?;
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("inspecting runtime directory {}", dir.display()));
            }
        }
        verify_runtime_dir(dir)?;

        let path = dir.join("rh.sock");
        let lock_path = dir.join("daemon.lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        // Two daemons started at once (both bar modules) must not both bind:
        // the second would unlink the first one's socket. A daemon from
        // before the lock does not hold it, so a live socket still counts.
        // SAFETY: flock on a file descriptor we own.
        let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if !locked || connect_to(&path, None).is_ok() {
            return Err(AlreadyRunning(path).into());
        }
        let _ = std::fs::remove_file(&path);
        let inner = std::os::unix::net::UnixListener::bind(&path)
            .with_context(|| format!("binding {}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let sock_meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("inspecting socket {}", path.display()))?;
        let (dev, ino) = (sock_meta.dev(), sock_meta.ino());
        SOCKET_DEV.store(dev, Ordering::Relaxed);
        SOCKET_INO.store(ino, Ordering::Relaxed);
        SOCKET_SET.store(true, Ordering::Release);
        Ok(Listener {
            inner,
            path,
            dev,
            ino,
            _lock: lock,
        })
    }

    pub fn socket_id(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }

    pub fn accept(&self) -> std::io::Result<Stream> {
        self.inner.accept().map(|(s, _)| s)
    }

    pub fn cleanup(&self) {
        if owns_socket(&self.path, self.dev, self.ino) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Removes the socket when the daemon is told to stop (SIGTERM from
    /// systemd, SIGINT from a terminal, SIGHUP when its session ends), so no
    /// stale `rh.sock` is left for clients to try. `last` runs first on a
    /// thread of its own, to save what is only in memory; if it takes longer
    /// than `LAST_WORDS`, or a second signal comes, the daemon goes anyway.
    pub fn cleanup_on_signal(&self, last: impl FnOnce() + Send + 'static) {
        let Ok(c) = std::ffi::CString::new(self.path.as_os_str().as_encoded_bytes()) else {
            return;
        };
        if SOCKET.set(c).is_err() {
            return;
        }
        let mut ends = [0; 2];
        // SAFETY: ends has room for the two descriptors, which nothing else
        // owns or closes.
        let piped = unsafe { libc::pipe(ends.as_mut_ptr()) } == 0;
        if piped {
            for fd in ends {
                // SAFETY: fd was just opened.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            WAKE.store(ends[1], std::sync::atomic::Ordering::Release);
            std::thread::spawn(move || {
                let mut b = [0u8; 1];
                loop {
                    // SAFETY: b is one byte long and ends[0] stays open.
                    match unsafe { libc::read(ends[0], b.as_mut_ptr().cast(), 1) } {
                        1 => break,
                        -1 if std::io::Error::last_os_error().kind()
                            == std::io::ErrorKind::Interrupted => {}
                        _ => return,
                    }
                }
                last();
                remove_owned_socket();
                std::process::exit(0);
            });
        }
        // SAFETY: both handlers only call async-signal-safe functions.
        unsafe {
            libc::signal(libc::SIGALRM, leave as *const () as libc::sighandler_t);
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::signal(sig, on_signal as *const () as libc::sighandler_t);
            }
        }
    }
}

#[cfg(unix)]
static SOCKET: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();
#[cfg(unix)]
static SOCKET_DEV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(unix)]
static SOCKET_INO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(unix)]
static SOCKET_SET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The end of the pipe that wakes the thread with the last words, or -1.
#[cfg(unix)]
static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
/// Seconds the last words may take.
#[cfg(unix)]
const LAST_WORDS: libc::c_uint = 2;

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    // Taken by the first signal, so a second one leaves at once.
    let fd = WAKE.swap(-1, std::sync::atomic::Ordering::AcqRel);
    // SAFETY: alarm and write are async-signal-safe.
    if fd >= 0 && unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) } == 1 {
        unsafe { libc::alarm(LAST_WORDS) };
        return;
    }
    leave(sig)
}

#[cfg(unix)]
extern "C" fn leave(_sig: libc::c_int) {
    if SOCKET_SET.load(std::sync::atomic::Ordering::Acquire) {
        if let Some(p) = SOCKET.get() {
            // SAFETY: lstat, unlink and _exit are async-signal-safe; p is a
            // valid C string that lives for the whole program.
            unsafe {
                let mut st: libc::stat = std::mem::zeroed();
                if libc::lstat(p.as_ptr(), &mut st) == 0
                    && st.st_dev as u64 == SOCKET_DEV.load(std::sync::atomic::Ordering::Relaxed)
                    && st.st_ino as u64 == SOCKET_INO.load(std::sync::atomic::Ordering::Relaxed)
                {
                    libc::unlink(p.as_ptr());
                }
            }
        }
    }
    // A requested stop is a clean exit, so systemd does not mark the unit
    // failed. SAFETY: as above.
    unsafe { libc::_exit(0) }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn refuses_symlink_or_world_writable_runtime_dir() {
        let root = std::env::temp_dir().join(format!("rh-tr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let target = root.join("real");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();

        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(verify_runtime_dir(&link).is_err());
        assert!(Listener::bind_in(&link).is_err());
        assert!(connect_to(&link.join("rh.sock"), None).is_err());

        let open_dir = root.join("open");
        std::fs::create_dir_all(&open_dir).unwrap();
        std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(verify_runtime_dir(&open_dir).is_err());
        assert!(connect_to(&open_dir.join("rh.sock"), None).is_err());

        // A symlinked daemon.lock inside an owned directory is refused.
        let lock_dir = root.join("lockdir");
        std::fs::create_dir_all(&lock_dir).unwrap();
        std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(root.join("victim"), lock_dir.join("daemon.lock")).unwrap();
        assert!(Listener::bind_in(&lock_dir).is_err());
        assert!(!root.join("victim").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn owns_socket_checks_inode_before_removing() {
        let root = std::env::temp_dir().join(format!("rh-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir1 = root.join("d1");
        let l1 = Listener::bind_in(&dir1).unwrap();
        let (dev, ino) = l1.socket_id();
        let sock = dir1.join("rh.sock");
        assert!(owns_socket(&sock, dev, ino));
        // Replace the socket file with a new file (different inode).
        std::fs::remove_file(&sock).unwrap();
        std::fs::write(&sock, b"replacement").unwrap();
        assert!(!owns_socket(&sock, dev, ino));
        l1.cleanup();
        assert!(sock.exists(), "cleanup must not unlink another socket");
        let _ = std::fs::remove_dir_all(&root);
    }
}
