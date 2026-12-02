//! The daemon's local socket. A Unix socket only the user can open on Linux
//! and macOS; on Windows a localhost TCP port guarded by a random token,
//! both written to a file in the user's own runtime directory (the way
//! Switchyard does it).

use anyhow::{Context, Result, anyhow};
use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
pub type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub type Stream = std::net::TcpStream;

#[cfg(unix)]
pub fn connect_to(path: &Path, timeout: Option<Duration>) -> Result<Stream> {
    let s = Stream::connect(path).with_context(|| format!("cannot reach {}", path.display()))?;
    s.set_read_timeout(timeout)?;
    s.set_write_timeout(timeout)?;
    Ok(s)
}

/// Reads the port and token from `path` and sends the token first.
#[cfg(windows)]
pub fn connect_to(path: &Path, timeout: Option<Duration>) -> Result<Stream> {
    use std::io::Write;
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot reach {}", path.display()))?;
    let (port, token) = parse_endpoint(&text).ok_or_else(|| anyhow!("bad {}", path.display()))?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = match timeout {
        Some(t) => Stream::connect_timeout(&addr, t),
        None => Stream::connect(addr),
    }
    .with_context(|| format!("cannot reach {}", path.display()))?;
    s.set_read_timeout(timeout)?;
    s.set_write_timeout(timeout)?;
    s.write_all(format!("AUTH {token}\n").as_bytes())?;
    Ok(s)
}

/// `<port> <token>` as the daemon writes it.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_endpoint(text: &str) -> Option<(u16, &str)> {
    let mut it = text.split_whitespace();
    let port = it.next()?.parse().ok()?;
    let token = it.next()?;
    Some((port, token))
}

/// Connects to the Tannoy daemon.
pub fn connect() -> Result<Stream> {
    let path = crate::paths::socket_path();
    connect_to(&path, None).map_err(|_| {
        anyhow!(
            "cannot reach the Tannoy daemon at {} (start it with `tannoy daemon`)",
            path.display()
        )
    })
}

pub fn daemon_alive() -> bool {
    connect().is_ok()
}

/// Two connected streams, for tests.
pub fn pair() -> std::io::Result<(Stream, Stream)> {
    #[cfg(unix)]
    {
        Stream::pair()
    }
    #[cfg(windows)]
    {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let a = Stream::connect(l.local_addr()?)?;
        let (b, _) = l.accept()?;
        Ok((a, b))
    }
}

/// Another daemon holds the lock. Not a failure: `tannoy daemon` exits with
/// [`ALREADY_RUNNING`] so a systemd unit does not keep restarting it.
#[derive(Debug)]
pub struct AlreadyRunning(pub std::path::PathBuf);

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a Tannoy daemon is already running ({})",
            self.0.display()
        )
    }
}

impl std::error::Error for AlreadyRunning {}

/// The exit status of a daemon that found another one running (EX_TEMPFAIL);
/// `packaging/systemd/tannoy.service` names it in `RestartPreventExitStatus`.
pub const ALREADY_RUNNING: i32 = 75;

pub struct Listener {
    #[cfg(unix)]
    inner: std::os::unix::net::UnixListener,
    #[cfg(windows)]
    inner: std::net::TcpListener,
    auth: Auth,
    /// Held for the daemon's lifetime; the system drops the lock if it dies.
    _lock: std::fs::File,
}

/// Checks a new client. On Unix the socket's file mode already did; on
/// Windows its first line must carry the token.
#[derive(Clone)]
pub struct Auth {
    #[cfg(windows)]
    token: String,
}

impl Auth {
    pub fn check(&self, reader: &mut BufReader<Stream>) -> bool {
        #[cfg(unix)]
        {
            let _ = reader;
            true
        }
        #[cfg(windows)]
        {
            use std::io::BufRead;
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                return false;
            }
            line.trim_end()
                .strip_prefix("AUTH ")
                .is_some_and(|t| t == self.token)
        }
    }
}

impl Listener {
    pub fn bind() -> Result<Listener> {
        let dir = crate::paths::runtime_dir();
        std::fs::create_dir_all(&dir)?;
        let path = crate::paths::socket_path();
        // Two daemons started at once (the bar and the art module) must not
        // both bind: the second would unlink the first one's socket.
        let Some(lock) = lock(&crate::paths::lock_path())? else {
            return Err(AlreadyRunning(path).into());
        };
        let _ = std::fs::remove_file(&path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            let inner = std::os::unix::net::UnixListener::bind(&path)
                .with_context(|| format!("binding {}", path.display()))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Listener {
                inner,
                auth: Auth {},
                _lock: lock,
            })
        }
        #[cfg(windows)]
        {
            let inner = std::net::TcpListener::bind(("127.0.0.1", 0))?;
            let port = inner.local_addr()?.port();
            let token = random_token();
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, format!("{port} {token}\n"))?;
            std::fs::rename(&tmp, &path)?;
            Ok(Listener {
                inner,
                auth: Auth { token },
                _lock: lock,
            })
        }
    }

    pub fn accept(&self) -> std::io::Result<Stream> {
        self.inner.accept().map(|(s, _)| s)
    }

    pub fn auth(&self) -> Auth {
        self.auth.clone()
    }
}

/// Takes the daemon lock: `flock` on Unix, a file nobody else may open on
/// Windows. `None` when another daemon holds it.
#[cfg(unix)]
fn lock(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    // SAFETY: flock on a file descriptor we own.
    let locked = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    Ok(locked.then_some(f))
}

#[cfg(windows)]
fn lock(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    /// ERROR_SHARING_VIOLATION: another process has the file open.
    const SHARING_VIOLATION: i32 = 32;
    match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(path)
    {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
fn random_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..4u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i ^ std::process::id() as u64);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_files() {
        assert_eq!(parse_endpoint("51234 abc\n"), Some((51234, "abc")));
        assert_eq!(parse_endpoint("51234"), None);
        assert_eq!(parse_endpoint("x abc"), None);
    }
}
