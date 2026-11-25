//! Where a daemon runs: in a process of its own, or inside another program (a test).

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, mpsc};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;

use crate::DaemonConfig;
use crate::claim::Claim;
use crate::filesystem::sha256_hex;
use crate::handoff::{Handed, Pty};
use crate::session_store::SessionStore;

/// How often the socket's file is looked for.
const SOCKET_CHECK: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub enum Process {
    Embedded,
    Own(Arc<OwnProcess>),
}

/// The daemon's own process, which another build can take over ([`crate::handoff`]).
pub struct OwnProcess {
    claim: Mutex<Claim>,
    /// The SHA-256 of the binary it runs, as it was when the process started.
    pub binary_sha256: String,
    /// Where the state goes while it is handed over.
    pub state_dir: PathBuf,
    /// No more connections: the daemon is ending.
    stopped: Notify,
}

impl OwnProcess {
    pub fn new(claim: Claim, state_dir: PathBuf) -> std::io::Result<Self> {
        Ok(Self { claim: Mutex::new(claim), binary_sha256: sha256_of(&std::env::current_exe()?)?, state_dir, stopped: Notify::new() })
    }

    /// Give the socket up, before the terminals end: they may take a while, and another daemon
    /// may be started meanwhile.
    pub fn stop_listening(&self) {
        self.stopped.notify_one();
        if let Err(error) = self.claim().release() {
            tracing::warn!(%error, "the socket is left behind");
        }
    }

    /// What the next daemon needs to go on from here. PTYs are not read from now on
    /// ([`crate::pty_manager::PtyManager::take_back`]).
    pub async fn hand_over(&self, store: &SessionStore) -> Handed {
        let ptys = store.pty_manager();
        let handed = ptys.hand_over().await;
        let session = store.session().await;
        let claim = self.claim();
        Handed {
            ptys: handed.into_iter().map(Pty::from_pty).collect(),
            session: Some(session),
            ptys_started: ptys.started() as u64,
            listener: claim.listener.as_raw_fd(),
            lock: claim.lock.as_raw_fd(),
            socket_path: claim.path.to_string_lossy().into_owned(),
            socket_device: claim.identity.device,
            socket_inode: claim.identity.inode,
            socket_changed: claim.identity.changed,
            socket_changed_nanos: claim.identity.changed_nanos,
        }
    }

    pub fn claim(&self) -> MutexGuard<'_, Claim> {
        self.claim.lock().expect("nothing panics with the claim")
    }

    /// Its socket, to accept from.
    fn listener(&self) -> std::io::Result<UnixListener> {
        let listener = self.claim().listener.try_clone()?;
        listener.set_nonblocking(true)?;
        UnixListener::from_std(listener)
    }

    /// The connections made to its socket, which is put back should its file go.
    pub fn connections(
        self: &Arc<Self>,
    ) -> std::io::Result<impl Stream<Item = std::io::Result<UnixStream>> + use<>> {
        let own = self.clone();
        let mut listener = own.listener()?;
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let mut check = tokio::time::interval(SOCKET_CHECK);
            loop {
                tokio::select! {
                    () = own.stopped.notified() => {
                        drop(listener);
                        // The server would take the end of its connections for its own.
                        return tx.closed().await;
                    }
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            if tx.send(Ok(stream)).await.is_err() {
                                return; // the daemon stopped
                            }
                        }
                        Err(error) => {
                            // Out of descriptors, say: the next one may do better.
                            tracing::warn!(%error, "a connection was not accepted");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    },
                    _ = check.tick() => {
                        let restored = own.claim().restore_socket();
                        match restored.and_then(|restored| restored.then(|| own.listener()).transpose()) {
                            Ok(None) => {}
                            Ok(Some(restored)) => {
                                tracing::warn!("the socket was gone and is back");
                                listener = restored;
                            }
                            Err(error) => tracing::warn!(%error, "the socket is gone"),
                        }
                    }
                }
            }
        });
        Ok(ReceiverStream::new(rx))
    }
}

fn sha256_of(path: &Path) -> std::io::Result<String> {
    Ok(sha256_hex(&std::fs::read(path)?))
}

/// Go on from what the daemon before this one handed over: its session, with its PTYs.
pub async fn take_over(handed: Handed, config: &DaemonConfig) -> Result<SessionStore, String> {
    let session = handed.session.ok_or("no session")?;
    let store = SessionStore::restore(session, config);
    let ptys = store.pty_manager();
    ptys.set_started(usize::try_from(handed.ptys_started).map_err(|error| error.to_string())?);
    for pty in handed.ptys {
        let id = pty.id.clone();
        // One that cannot be taken over must not cost the others.
        let taken = match pty.into_pty() {
            Ok(pty) => ptys.take_over(pty).await,
            Err(error) => Err(error),
        };
        match taken {
            Ok(()) => tracing::info!(session_id = %id, "pty session taken over"),
            Err(error) => tracing::error!(session_id = %id, %error, "pty session lost"),
        }
    }
    Ok(store)
}

/// Resolves with the signal that asks the process to end. A hang-up does not: the daemon
/// outlives the terminal or ssh session it was started from.
pub async fn stop_signal() -> std::io::Result<&'static str> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    loop {
        tokio::select! {
            _ = interrupt.recv() => return Ok("SIGINT"),
            _ = terminate.recv() => return Ok("SIGTERM"),
            _ = hangup.recv() => tracing::info!("SIGHUP ignored"),
        }
    }
}

/// Who started this process, for the log: daemons appear from places nobody remembers.
pub fn launcher() -> String {
    // SAFETY: reads a number.
    let parent = unsafe { libc::getppid() };
    let command = std::process::Command::new("ps").args(["-o", "command=", "-p", &parent.to_string()]).output();
    match command {
        Ok(output) => format!("{parent} {}", String::from_utf8_lossy(&output.stdout).trim()),
        Err(error) => format!("{parent} ({error})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty_manager::BufferEvent;
    use treeterm_proto::treeterm::{Session, SessionLock, WorkspaceRef};

    #[tokio::test]
    async fn a_session_goes_on_without_the_lock_and_without_what_cannot() {
        let session = Session {
            id: "session-1".into(),
            version: 9,
            lock: Some(SessionLock { acquired_at: 1, expires_at: i64::MAX }),
            workspace_refs: vec![WorkspaceRef { id: "w".into(), path: "/w".into() }],
            workspace_data_dir: "/old".into(),
            daemon_program: "/old/daemon".into(),
            ..Session::default()
        };
        let pty = |id: &str, cols: u32| Pty {
            id: id.into(),
            cols,
            rows: 24,
            exit_code: Some(0),
            recent: vec![],
            ..Pty::default()
        };
        let handed = Handed {
            session: Some(session),
            ptys: vec![pty("lost", 70_000), pty("kept", 80)],
            ptys_started: 12,
            ..Handed::default()
        };
        let config = DaemonConfig {
            workspaces_dir: "/new".into(),
            program: "/new/daemon".into(),
            socket_path: "/new/d.sock".into(),
        };
        let store = take_over(handed, &config).await.unwrap();
        let session = store.session().await;
        assert_eq!((session.id.as_str(), session.version, session.lock), ("session-1", 9, None));
        assert_eq!((session.workspace_data_dir.as_str(), session.workspace_refs.len()), ("/new", 1));
        assert_eq!((session.daemon_program.as_str(), session.daemon_socket.as_str()), ("/new/daemon", "/new/d.sock"));
        let ids: Vec<String> = store.pty_manager().list_sessions().await.into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["kept"]);
        assert_eq!(store.pty_manager().started(), 12);
        // Not read: it has no PTY any more.
        let (events, _) = store.pty_manager().subscribe_with_initial_state("kept").await.unwrap();
        assert!(matches!(events[0], BufferEvent::Resize { .. }));
        assert!(take_over(Handed::default(), &config).await.is_err());
    }

    #[test]
    fn the_launcher_is_named() {
        let launcher = launcher();
        // SAFETY: reads a number.
        let parent = unsafe { libc::getppid() };
        assert!(launcher.starts_with(&parent.to_string()), "{launcher}");
    }
}
