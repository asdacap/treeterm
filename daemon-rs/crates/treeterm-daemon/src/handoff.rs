//! Replacing a running daemon by another build of it, in place.
//!
//! The daemon writes down what it is ([`Handed`]), has the other build read that back (a trial
//! run, `--check-handoff`), and only then becomes it: `exec` keeps the process, so its
//! children (the shells) stay its children, and the descriptors left open over it (the PTYs'
//! masters, the listening socket, the lock) go on working. Connections end; clients that
//! connect meanwhile wait in the socket's queue.
//!
//! `Handed` is read by other builds: fields are only ever added, with new tags.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use prost::Message;
use treeterm_proto::treeterm::Session;

use crate::claim::{Claim, SocketFile};
use crate::pty_manager::{BufferEvent, HandedPty};
use crate::terminal_state::TerminalState;

/// `--resume <fd>`: go on from the state in that descriptor.
pub const RESUME_ARG: &str = "--resume";
/// `--check-handoff`: read the state on stdin and answer [`CHECK_ANSWER`].
pub const CHECK_ARG: &str = "--check-handoff";
/// Said aloud, as a build from before hand-overs ignores its arguments and exits happily.
const CHECK_ANSWER: &str = "treeterm handoff ok";
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, PartialEq, Message)]
pub struct Handed {
    #[prost(message, optional, tag = "1")]
    pub session: Option<Session>,
    #[prost(message, repeated, tag = "2")]
    pub ptys: Vec<Pty>,
    #[prost(uint64, tag = "3")]
    pub ptys_started: u64,
    #[prost(int32, tag = "4")]
    pub listener: RawFd,
    #[prost(int32, tag = "5")]
    pub lock: RawFd,
    #[prost(string, tag = "6")]
    pub socket_path: String,
    #[prost(uint64, tag = "7")]
    pub socket_device: u64,
    #[prost(uint64, tag = "8")]
    pub socket_inode: u64,
    #[prost(int64, tag = "9")]
    pub socket_changed: i64,
    #[prost(int64, tag = "10")]
    pub socket_changed_nanos: i64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Pty {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(int32, optional, tag = "2")]
    pub master: Option<RawFd>,
    #[prost(int32, tag = "3")]
    pub child_pid: i32,
    #[prost(string, tag = "4")]
    pub cwd: String,
    #[prost(uint32, tag = "5")]
    pub cols: u32,
    #[prost(uint32, tag = "6")]
    pub rows: u32,
    #[prost(message, repeated, tag = "7")]
    pub state: Vec<Event>,
    #[prost(message, repeated, tag = "8")]
    pub recent: Vec<Event>,
    #[prost(int64, tag = "9")]
    pub created_at: i64,
    #[prost(int64, tag = "10")]
    pub last_activity: i64,
    #[prost(int32, optional, tag = "11")]
    pub exit_code: Option<i32>,
    #[prost(string, optional, tag = "12")]
    pub handle: Option<String>,
}

/// Output, or with a size (never zero) a resize.
#[derive(Clone, PartialEq, Message)]
pub struct Event {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
    #[prost(uint32, tag = "2")]
    pub cols: u32,
    #[prost(uint32, tag = "3")]
    pub rows: u32,
}

fn cells(count: u32) -> Result<u16, String> {
    u16::try_from(count).map_err(|_| format!("{count} is no terminal size"))
}

fn to_events(events: &[BufferEvent]) -> Vec<Event> {
    events
        .iter()
        .map(|event| match event {
            BufferEvent::Data(data) => Event { data: data.clone(), cols: 0, rows: 0 },
            BufferEvent::Resize { cols, rows } => {
                Event { data: Vec::new(), cols: u32::from(*cols), rows: u32::from(*rows) }
            }
        })
        .collect()
}

fn from_events(events: Vec<Event>) -> Result<Vec<BufferEvent>, String> {
    events
        .into_iter()
        .map(|event| match (event.cols, event.rows) {
            (0, 0) => Ok(BufferEvent::Data(event.data)),
            (cols, rows) => Ok(BufferEvent::Resize { cols: cells(cols)?, rows: cells(rows)? }),
        })
        .collect()
}

impl Pty {
    pub fn from_pty(pty: HandedPty) -> Self {
        Self {
            id: pty.id,
            master: pty.master,
            child_pid: pty.child_pid,
            cwd: pty.cwd,
            cols: u32::from(pty.cols),
            rows: u32::from(pty.rows),
            state: to_events(&pty.state),
            recent: to_events(&pty.recent),
            created_at: pty.created_at,
            last_activity: pty.last_activity,
            exit_code: pty.exit_code,
            handle: pty.handle,
        }
    }

    pub fn into_pty(self) -> Result<HandedPty, String> {
        Ok(HandedPty {
            id: self.id,
            master: self.master,
            child_pid: self.child_pid,
            cwd: self.cwd,
            cols: cells(self.cols)?,
            rows: cells(self.rows)?,
            state: from_events(self.state)?,
            recent: from_events(self.recent)?,
            created_at: self.created_at,
            last_activity: self.last_activity,
            exit_code: self.exit_code,
            handle: self.handle,
        })
    }
}

impl Handed {
    pub fn decode_bytes(bytes: &[u8]) -> Result<Self, String> {
        let handed = Self::decode(bytes).map_err(|error| error.to_string())?;
        match handed.session {
            Some(_) => Ok(handed),
            None => Err("no session".to_owned()),
        }
    }

    /// Everything inherited but the state: closed by the next `exec`, kept over this one.
    fn descriptors(&self) -> Vec<RawFd> {
        self.ptys.iter().filter_map(|pty| pty.master).chain([self.listener, self.lock]).collect()
    }

    /// Where the claim of the daemon that handed over is now this process's.
    ///
    /// # Safety
    /// The descriptors must be the ones this process inherited, owned by nobody else.
    pub unsafe fn claim(&self) -> Claim {
        for fd in self.descriptors() {
            set_cloexec(fd, true);
        }
        Claim {
            path: PathBuf::from(&self.socket_path),
            // SAFETY: the caller's.
            listener: unsafe { std::os::unix::net::UnixListener::from_raw_fd(self.listener) },
            lock: unsafe { OwnedFd::from_raw_fd(self.lock) },
            identity: SocketFile {
                device: self.socket_device,
                inode: self.socket_inode,
                changed: self.socket_changed,
                changed_nanos: self.socket_changed_nanos,
            },
        }
    }
}

fn set_cloexec(fd: RawFd, on: bool) {
    // SAFETY: changes a flag of a descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        let flags = if on { flags | libc::FD_CLOEXEC } else { flags & !libc::FD_CLOEXEC };
        libc::fcntl(fd, libc::F_SETFD, flags);
    }
}

/// `bytes` in a file only its descriptor reaches: it holds what is on people's screens.
fn private_file(directory: &Path, bytes: &[u8]) -> io::Result<std::fs::File> {
    let path = directory.join(format!(".handoff-{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
    std::fs::remove_file(&path)?;
    file.write_all(bytes)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

/// State written down for another build, which has read it back.
#[derive(Debug)]
pub struct Ready {
    binary: PathBuf,
    state: std::fs::File,
    descriptors: Vec<RawFd>,
}

impl Ready {
    /// Write `handed` down (in `directory`) and have `binary` read it back.
    pub async fn check(binary: &Path, handed: &Handed, directory: &Path) -> Result<Self, String> {
        let file = |error: io::Error| format!("cannot write the daemon's state: {error}");
        let state = private_file(directory, &handed.encode_to_vec()).map_err(file)?;
        let started = tokio::process::Command::new(binary)
            .arg(CHECK_ARG)
            .stdin(Stdio::from(state.try_clone().map_err(file)?))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("{} cannot be run: {error}", binary.display()))?;
        let checked = match tokio::time::timeout(CHECK_TIMEOUT, started.wait_with_output()).await {
            Ok(Ok(checked)) => checked,
            Ok(Err(error)) => return Err(format!("{}: {error}", binary.display())),
            Err(_) => return Err(format!("{} did not answer in time", binary.display())),
        };
        if !checked.status.success() || String::from_utf8_lossy(&checked.stdout).trim() != CHECK_ANSWER {
            let said = String::from_utf8_lossy(&checked.stderr);
            return Err(format!(
                "{} cannot go on from the running daemon ({}) {}",
                binary.display(),
                checked.status,
                said.trim()
            ));
        }
        let mut state = state;
        state.seek(SeekFrom::Start(0)).map_err(file)?;
        Ok(Self { binary: binary.to_owned(), state, descriptors: handed.descriptors() })
    }

    /// Become the other build. Comes back only with why that failed, everything as it was.
    pub fn replace_this_process(self) -> io::Error {
        let inherited: Vec<RawFd> = self.descriptors.iter().copied().chain([self.state.as_raw_fd()]).collect();
        for fd in &inherited {
            set_cloexec(*fd, false);
        }
        let error = Command::new(&self.binary).arg(RESUME_ARG).arg(self.state.as_raw_fd().to_string()).exec();
        for fd in &inherited {
            set_cloexec(*fd, true);
        }
        error
    }
}

/// `--check-handoff`.
pub fn check_stdin() -> Result<&'static str, String> {
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    check(&bytes)
}

fn check(bytes: &[u8]) -> Result<&'static str, String> {
    for pty in Handed::decode_bytes(bytes)?.ptys {
        let pty = pty.into_pty()?;
        TerminalState::new(pty.rows, pty.cols).restore(&pty.state);
    }
    Ok(CHECK_ANSWER)
}

/// The state `--resume` names.
///
/// # Safety
/// `fd` must be the descriptor this process inherited for it, owned by nobody else.
pub unsafe fn resume(fd: RawFd) -> Result<Handed, String> {
    // SAFETY: the caller's.
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    Handed::decode_bytes(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pty() -> HandedPty {
        HandedPty {
            id: "pty-1-1".into(),
            master: Some(9),
            child_pid: 42,
            cwd: "/w".into(),
            cols: 80,
            rows: 24,
            state: vec![BufferEvent::Resize { cols: 80, rows: 24 }, BufferEvent::Data(b"old".to_vec())],
            recent: vec![BufferEvent::Data(vec![0, 255]), BufferEvent::Resize { cols: 100, rows: 30 }],
            created_at: 1,
            last_activity: 2,
            exit_code: Some(0),
            handle: Some("h".into()),
        }
    }

    fn handed() -> Handed {
        Handed {
            session: Some(Session { id: "s".into(), version: 7, ..Session::default() }),
            ptys: vec![Pty::from_pty(pty())],
            ptys_started: 3,
            listener: 5,
            lock: 6,
            socket_path: "/s".into(),
            ..Handed::default()
        }
    }

    #[test]
    fn a_pty_comes_out_as_it_went_in() {
        let bytes = handed().encode_to_vec();
        let back = Handed::decode_bytes(&bytes).unwrap();
        assert_eq!(back, handed());
        assert_eq!(back.descriptors(), [9, 5, 6]);
        let (pty, back) = (pty(), back.ptys[0].clone().into_pty().unwrap());
        assert_eq!((back.id, back.master, back.child_pid, back.cwd), (pty.id, pty.master, pty.child_pid, pty.cwd));
        assert_eq!((back.cols, back.rows, back.state, back.recent), (pty.cols, pty.rows, pty.state, pty.recent));
        assert_eq!((back.created_at, back.last_activity), (pty.created_at, pty.last_activity));
        assert_eq!((back.exit_code, back.handle), (pty.exit_code, pty.handle));
        assert_eq!(check(&bytes), Ok(CHECK_ANSWER));
    }

    #[test]
    fn state_that_cannot_be_gone_on_from_is_refused() {
        assert!(check(b"not a message").is_err());
        assert_eq!(check(&Handed::default().encode_to_vec()), Err("no session".to_owned()));
        let mut wide = handed();
        wide.ptys[0].cols = 70_000;
        assert_eq!(check(&wide.encode_to_vec()), Err("70000 is no terminal size".to_owned()));
        let mut wide = handed();
        wide.ptys[0].recent[1].rows = 70_000;
        assert!(check(&wide.encode_to_vec()).is_err());
    }

    #[tokio::test]
    async fn a_binary_that_does_not_answer_the_check_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let check = async |binary: &Path| Ready::check(binary, &handed(), dir.path()).await.map(|_| ());
        // As a build from before hand-overs would, finding itself running.
        let silent = check(&script("silent", "exit 0")).await.unwrap_err();
        assert!(silent.contains("cannot go on"), "{silent}");
        let failing = check(&script("failing", "echo 'bad state' >&2; exit 1")).await.unwrap_err();
        assert!(failing.contains("bad state"), "{failing}");
        let missing = check(&dir.path().join("missing")).await.unwrap_err();
        assert!(missing.contains("cannot be run"), "{missing}");
        let good = script("good", &format!("cat > '{}/read'; echo '{CHECK_ANSWER}'", dir.path().display()));
        check(&good).await.unwrap();
        // It was given the state, and no file of it is left.
        let read = std::fs::read(dir.path().join("read")).unwrap();
        assert_eq!(Handed::decode_bytes(&read).unwrap(), handed());
        assert!(std::fs::read_dir(dir.path()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".handoff")));
        let nowhere = Ready::check(&good, &handed(), &dir.path().join("none")).await.unwrap_err();
        assert!(nowhere.contains("cannot write"), "{nowhere}");
    }

    #[tokio::test]
    async fn a_failed_exec_leaves_everything_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let (file, other) = (tempfile::tempfile().unwrap(), tempfile::tempfile().unwrap());
        let ready = Ready {
            binary: dir.path().join("gone"),
            state: private_file(dir.path(), b"x").unwrap(),
            descriptors: vec![file.as_raw_fd(), other.as_raw_fd()],
        };
        assert_eq!(ready.replace_this_process().kind(), io::ErrorKind::NotFound);
        for file in [file, other] {
            // SAFETY: reads a flag.
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
    }

    #[test]
    fn a_resumed_state_is_read_from_its_descriptor() {
        use std::os::fd::IntoRawFd;
        let dir = tempfile::tempdir().unwrap();
        let fd = |bytes: &[u8]| private_file(dir.path(), bytes).unwrap().into_raw_fd();
        // SAFETY: descriptors made here.
        let (good, bad) = unsafe { (resume(fd(&handed().encode_to_vec())), resume(fd(b"\xff"))) };
        assert_eq!(good.unwrap(), handed());
        assert!(bad.is_err());
    }
}
