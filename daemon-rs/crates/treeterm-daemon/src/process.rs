//! Where a daemon runs: in a process of its own, or inside another program (a test).

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, mpsc};
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;

use crate::claim::Claim;

/// How often the socket's file is looked for.
const SOCKET_CHECK: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub enum Process {
    Embedded,
    Own(Arc<OwnProcess>),
}

/// The daemon's own process.
pub struct OwnProcess {
    claim: Mutex<Claim>,
    /// No more connections: the daemon is ending.
    stopped: Notify,
}

impl OwnProcess {
    pub fn new(claim: Claim) -> Self {
        Self { claim: Mutex::new(claim), stopped: Notify::new() }
    }

    /// Give the socket up, before the terminals end: they may take a while, and another daemon
    /// may be started meanwhile.
    pub fn stop_listening(&self) {
        self.stopped.notify_one();
        if let Err(error) = self.claim().release() {
            tracing::warn!(%error, "the socket is left behind");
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

    #[test]
    fn the_launcher_is_named() {
        let launcher = launcher();
        // SAFETY: reads a number.
        let parent = unsafe { libc::getppid() };
        assert!(launcher.starts_with(&parent.to_string()), "{launcher}");
    }
}
