//! One daemon per socket.
//!
//! A daemon holds a lock on `<socket>.lock` for as long as it lives, and answers on its
//! socket. Another one starting finds either and leaves: it never removes a socket somebody
//! answers on, however long they take. On the way out a daemon removes only what is its own.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum ClaimError {
    /// Another daemon has the socket.
    Taken(PathBuf),
    Io { path: PathBuf, source: io::Error },
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClaimError::Taken(path) => write!(f, "another daemon has {}", path.display()),
            ClaimError::Io { path, source } => write!(f, "{}: {source}", path.display()),
        }
    }
}

impl std::error::Error for ClaimError {}

/// A socket this daemon listens on, and the lock that makes it the only one.
#[derive(Debug)]
pub struct Claim {
    pub path: PathBuf,
    pub listener: UnixListener,
    pub lock: OwnedFd,
    pub identity: SocketFile,
}

/// Which file a socket is: its inode may be another's once it is gone, but not since when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketFile {
    pub device: u64,
    pub inode: u64,
    pub changed: i64,
    pub changed_nanos: i64,
}

fn lock_path(socket: &Path) -> PathBuf {
    let mut name = socket.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

fn identity(socket: &Path) -> io::Result<SocketFile> {
    let meta = fs::symlink_metadata(socket)?;
    Ok(SocketFile {
        device: meta.dev(),
        inode: meta.ino(),
        changed: meta.ctime(),
        changed_nanos: meta.ctime_nsec(),
    })
}

impl Claim {
    /// Claim `path`. A daemon that has it and answers keeps it; one that does not answer may be
    /// on its way out, and has `patience` to get there.
    pub fn new(path: &Path, patience: Duration) -> Result<Self, ClaimError> {
        let deadline = Instant::now() + patience;
        loop {
            match Self::attempt(path) {
                Err(ClaimError::Taken(_)) if Instant::now() < deadline && UnixStream::connect(path).is_err() => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                result => return result,
            }
        }
    }

    fn attempt(path: &Path) -> Result<Self, ClaimError> {
        let io = |source| ClaimError::Io { path: path.to_owned(), source };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io)?;
        }
        let lock = lock(&lock_path(path))?.ok_or_else(|| ClaimError::Taken(path.to_owned()))?;
        // A daemon from before there were locks has only its socket.
        match UnixStream::connect(path) {
            Ok(_) => return Err(ClaimError::Taken(path.to_owned())),
            Err(error) => match error.kind() {
                io::ErrorKind::NotFound => {}
                io::ErrorKind::ConnectionRefused
                    if fs::symlink_metadata(path).map_err(io)?.file_type().is_socket() =>
                {
                    tracing::info!(?path, "removing a socket nobody listens on");
                    fs::remove_file(path).map_err(io)?;
                }
                _ => return Err(io(error)),
            },
        }
        let (listener, identity) = bind(path).map_err(io)?;
        Ok(Self { path: path.to_owned(), listener, lock, identity })
    }

    /// Put the socket back if its file is gone (a cleaner of temporary files): nobody could
    /// reach this daemon, nor start another while it holds the lock. Whether it was.
    pub fn restore_socket(&mut self) -> io::Result<bool> {
        match identity(&self.path) {
            Ok(_) => return Ok(false), // this daemon's, or not its to replace
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        (self.listener, self.identity) = bind(&self.path)?;
        Ok(true)
    }

    /// Remove the socket, if it is still this daemon's.
    pub fn release(&self) -> io::Result<()> {
        match identity(&self.path) {
            Ok(now) if now == self.identity => fs::remove_file(&self.path),
            Ok(_) => Ok(()), // another daemon's
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn bind(path: &Path) -> io::Result<(UnixListener, SocketFile)> {
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok((listener, identity(path)?))
}

/// The lock on `path`, unless another process holds it.
fn lock(path: &Path) -> Result<Option<OwnedFd>, ClaimError> {
    let io = |source| ClaimError::Io { path: path.to_owned(), source };
    let file: File =
        OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(path).map_err(io)?;
    // SAFETY: locks a descriptor that is open.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file.into()));
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::WouldBlock => Ok(None),
        _ => Err(io(error)),
    }
}

/// Write `path` with this process's id.
pub fn write_pid(path: &Path) -> io::Result<()> {
    fs::write(path, std::process::id().to_string())
}

/// Remove `path` if it holds this process's id.
pub fn remove_pid(path: &Path) -> io::Result<()> {
    match fs::read_to_string(path) {
        Ok(pid) if pid.trim() == std::process::id().to_string() => fs::remove_file(path),
        Ok(_) => Ok(()), // another daemon's
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("ttc").tempdir_in("/tmp").unwrap()
    }

    /// At once. A shell another test forks holds this process's locks and sockets until it
    /// runs its program: waiting for that is [`claim_soon`]'s.
    fn claim(path: &Path) -> Result<Claim, ClaimError> {
        Claim::new(path, Duration::ZERO)
    }

    fn claim_soon(path: &Path) -> Claim {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match claim(path) {
                Err(ClaimError::Taken(_)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => return result.unwrap(),
            }
        }
    }

    #[test]
    fn a_claimed_socket_is_taken_until_its_daemon_is_gone() {
        let dir = dir();
        let path = dir.path().join("sub/d.sock");
        let first = claim(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(matches!(claim(&path), Err(ClaimError::Taken(_))));
        // Even when its socket was removed: the lock is still held.
        fs::remove_file(&path).unwrap();
        assert!(matches!(claim(&path), Err(ClaimError::Taken(_))));
        drop(first);
        drop(claim_soon(&path));
        // One on its way out is waited for.
        let leaving = claim_soon(&path);
        fs::remove_file(&path).unwrap();
        let waiting = path.clone();
        let next = std::thread::spawn(move || Claim::new(&waiting, Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!next.is_finished());
        drop(leaving);
        drop(next.join().unwrap().unwrap());
        // Left behind by a daemon that was killed.
        assert!(path.exists());
        drop(claim_soon(&path));
    }

    #[test]
    fn a_socket_whose_file_is_gone_is_put_back() {
        let dir = dir();
        let path = dir.path().join("sub/d.sock");
        let mut mine = claim(&path).unwrap();
        assert!(!mine.restore_socket().unwrap());
        fs::remove_dir_all(dir.path().join("sub")).unwrap();
        assert!(mine.restore_socket().unwrap());
        assert!(UnixStream::connect(&path).is_ok());
        assert!(!mine.restore_socket().unwrap());
        mine.release().unwrap();
        assert!(!path.exists(), "the one put back is its own");
        // Another's is left alone.
        let _other = UnixListener::bind(&path).unwrap();
        assert!(!mine.restore_socket().unwrap());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(dir.path().join("sub")).ok();
        fs::remove_dir_all(dir.path().join("sub")).ok();
        fs::write(dir.path().join("sub"), "a file").unwrap();
        assert!(mine.restore_socket().is_err());
    }

    #[test]
    fn a_daemon_without_a_lock_keeps_its_socket() {
        let dir = dir();
        let path = dir.path().join("d.sock");
        let old = UnixListener::bind(&path).unwrap();
        let error = claim(&path).unwrap_err();
        assert!(matches!(error, ClaimError::Taken(_)), "{error}");
        assert!(UnixStream::connect(&path).is_ok());
        drop(old);
        drop(claim_soon(&path));
    }

    #[test]
    fn what_is_not_a_socket_is_left_alone() {
        let dir = dir();
        let path = dir.path().join("d.sock");
        fs::write(&path, "kept").unwrap();
        let error = claim(&path).unwrap_err();
        assert!(matches!(error, ClaimError::Io { .. }), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "kept");
        let error = claim(&path.join("d.sock")).unwrap_err();
        assert!(error.to_string().contains("d.sock"), "{error}");
        // The lock's path is a directory.
        let other = dir.path().join("e.sock");
        fs::create_dir(lock_path(&other)).unwrap();
        assert!(matches!(claim(&other), Err(ClaimError::Io { .. })));
    }

    #[test]
    fn only_its_own_socket_and_pid_file_are_removed() {
        let dir = dir();
        let path = dir.path().join("d.sock");
        let mine = claim(&path).unwrap();
        fs::remove_file(&path).unwrap();
        mine.release().unwrap();
        let other = UnixListener::bind(&path).unwrap();
        mine.release().unwrap();
        assert!(path.exists());
        drop(other);
        fs::remove_file(&path).unwrap();
        drop(mine);
        claim_soon(&path).release().unwrap();
        assert!(!path.exists());

        let pid = dir.path().join("daemon.pid");
        remove_pid(&pid).unwrap();
        write_pid(&pid).unwrap();
        remove_pid(&pid).unwrap();
        assert!(!pid.exists());
        fs::write(&pid, "1").unwrap();
        remove_pid(&pid).unwrap();
        assert!(pid.exists());
        assert!(remove_pid(dir.path()).is_err());
    }
}
