//! Find or start the daemon on this machine (port of Electron's `ensureDaemonRunning`).

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::paths::SOCKET_PATH_ENV;
use crate::terminal_env::LAUNCHER_VARIABLES;
use crate::traffic::ByteCounter;
use crate::transport::{CONNECT_TIMEOUT, ConnectError, connect_unix, connect_unix_ready};

const SOCKET_POLL_ATTEMPTS: u32 = 20;
const SOCKET_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// The socket file appears at bind time; give the gRPC server a moment to start accepting.
const BIND_SETTLE: Duration = Duration::from_millis(300);

#[derive(Debug, Clone)]
pub struct LocalDaemonSpec {
    pub socket_path: PathBuf,
    pub binary: PathBuf,
    /// Appended with the daemon's stdout/stderr.
    pub log_path: PathBuf,
    /// The daemon's `~/.treeterm/daemon.pid`.
    pub pid_file: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStart {
    AlreadyRunning,
    Spawned { pid: u32 },
}

#[derive(Debug, thiserror::Error)]
pub enum LocalDaemonError {
    #[error("daemon executable not found at {0}")]
    BinaryMissing(PathBuf),
    #[error("cannot clear stale daemon state {path}: {source}")]
    StaleState { path: PathBuf, source: io::Error },
    #[error("cannot open daemon log {path}: {source}")]
    Log { path: PathBuf, source: io::Error },
    #[error("cannot spawn daemon {path}: {source}")]
    Spawn { path: PathBuf, source: io::Error },
    #[error("daemon did not create its socket at {0} in time")]
    SocketTimeout(PathBuf),
    #[error(transparent)]
    Connect(#[from] ConnectError),
}

/// Make sure a daemon is accepting connections on `spec.socket_path`, spawning one if not.
/// Must run on the tokio runtime.
pub async fn ensure_running(spec: &LocalDaemonSpec) -> Result<DaemonStart, LocalDaemonError> {
    // A single try: a stale socket is replaced at once (Electron waited up to 5 s for it).
    match connect_unix(&spec.socket_path).await {
        Ok(_probe) => return Ok(DaemonStart::AlreadyRunning),
        Err(error) if nobody_listens(&error) => tracing::info!(%error, "no daemon reachable; starting one"),
        // One that is slow to answer, or not this app's: starting another, or clearing its
        // socket away, would cost its terminals.
        Err(error) => return Err(error.into()),
    }

    // A stale pid file whose pid was recycled to a live process would make a daemon from
    // before they locked their socket exit immediately.
    remove_if_exists(&spec.pid_file)?;
    remove_if_exists(&spec.socket_path)?;

    let pid = spawn_detached(spec)?;
    wait_for_socket(&spec.socket_path).await?;
    tokio::time::sleep(BIND_SETTLE).await;
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    connect_unix_ready(&spec.socket_path, ByteCounter::default(), deadline).await?;
    Ok(DaemonStart::Spawned { pid })
}

/// Whether the socket is not there, or left behind by a daemon that is gone.
fn nobody_listens(error: &ConnectError) -> bool {
    match error {
        ConnectError::SocketMissing(_) => true,
        ConnectError::Io { source, .. } => {
            matches!(source.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound)
        }
        ConnectError::Transport { .. } | ConnectError::Timeout(_) => false,
    }
}

fn remove_if_exists(path: &Path) -> Result<(), LocalDaemonError> {
    match fs::remove_file(path) {
        Ok(()) => {
            tracing::info!(?path, "removed stale daemon state");
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(LocalDaemonError::StaleState {
            path: path.to_owned(),
            source,
        }),
    }
}

fn spawn_detached(spec: &LocalDaemonSpec) -> Result<u32, LocalDaemonError> {
    if !spec.binary.exists() {
        return Err(LocalDaemonError::BinaryMissing(spec.binary.clone()));
    }
    if let Some(dir) = spec.log_path.parent() {
        fs::create_dir_all(dir).map_err(|source| LocalDaemonError::Log {
            path: spec.log_path.clone(),
            source,
        })?;
    }
    let open_log = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&spec.log_path)
            .map_err(|source| LocalDaemonError::Log {
                path: spec.log_path.clone(),
                source,
            })
    };
    let mut child = daemon_command(spec)
        .stdin(Stdio::null())
        .stdout(open_log()?)
        .stderr(open_log()?)
        // Own process group: the daemon must outlive the app and not receive its ^C.
        .process_group(0)
        .spawn()
        .map_err(|source| LocalDaemonError::Spawn {
            path: spec.binary.clone(),
            source,
        })?;
    let pid = child.id();
    tracing::info!(pid, binary = ?spec.binary, "daemon spawned");
    // Reap the daemon if it exits while we run, so it never lingers as a zombie.
    std::thread::Builder::new()
        .name("daemon-reaper".into())
        .spawn(move || match child.wait() {
            Ok(status) => tracing::info!(pid, %status, "daemon exited"),
            Err(error) => tracing::error!(pid, %error, "waiting on daemon failed"),
        })
        .map_err(|source| LocalDaemonError::Spawn {
            path: spec.binary.clone(),
            source,
        })?;
    Ok(pid)
}

/// The daemon's program and environment.
fn daemon_command(spec: &LocalDaemonSpec) -> Command {
    let mut command = Command::new(&spec.binary);
    for variable in LAUNCHER_VARIABLES {
        command.env_remove(variable);
    }
    command.env(SOCKET_PATH_ENV, &spec.socket_path);
    command
}

async fn wait_for_socket(path: &Path) -> Result<(), LocalDaemonError> {
    for _ in 0..SOCKET_POLL_ATTEMPTS {
        if path.exists() {
            return Ok(());
        }
        tokio::time::sleep(SOCKET_POLL_INTERVAL).await;
    }
    Err(LocalDaemonError::SocketTimeout(path.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daemon_is_started_without_the_launchers_terminal_and_agent() {
        let command = daemon_command(&LocalDaemonSpec {
            socket_path: "/s".into(),
            binary: "/b".into(),
            log_path: "/l".into(),
            pid_file: "/p".into(),
        });
        let envs: Vec<_> = command.get_envs().collect();
        for variable in LAUNCHER_VARIABLES {
            assert!(envs.contains(&(variable.as_ref(), None)), "{variable}");
        }
        assert!(envs.contains(&(SOCKET_PATH_ENV.as_ref(), Some("/s".as_ref()))));
    }
}
