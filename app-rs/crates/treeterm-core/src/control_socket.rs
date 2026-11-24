//! The socket a running app answers `treeterm agent` on: one JSON request per line, one JSON
//! reply per line, from the same user's processes.

use std::io::{self, BufRead as _, Write as _};
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use futures::channel::{mpsc, oneshot};
use futures::{SinkExt as _, Stream};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};

/// Set in every terminal: the workspace and the tab it belongs to.
pub const WORKSPACE_ENV: &str = "TREETERM_WORKSPACE_ID";
pub const TAB_ENV: &str = "TREETERM_TAB_ID";
/// Set in a local session's terminals: the app's socket, and its program, for `agent`.
pub const APP_SOCKET_ENV: &str = "TREETERM_APP_SOCKET";
pub const BIN_ENV: &str = "TREETERM_BIN";

/// Beside the daemon's socket, so a sandboxed app (its own daemon) has its own. It does not
/// change while that daemon lives, as terminals keep it through restarts of the app.
pub fn socket_path(daemon_socket: &Path) -> PathBuf {
    daemon_socket.with_file_name("app.sock")
}

#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// Another app answers there; it goes on doing so.
    #[error("another TreeTerm answers on {0}")]
    InUse(PathBuf),
    #[error("cannot listen on {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

/// One request and where its reply goes.
pub struct Call {
    pub request: String,
    pub reply: oneshot::Sender<String>,
}

/// Listen on `path`. A socket nobody answers on is replaced; a live one is left alone.
/// Must run on the tokio runtime.
pub async fn bind(path: &Path) -> Result<UnixListener, BindError> {
    let io = |source| BindError::Io { path: path.to_owned(), source };
    match UnixStream::connect(path).await {
        Ok(_) => return Err(BindError::InUse(path.to_owned())),
        Err(error) => match error.kind() {
            io::ErrorKind::NotFound => {}
            // Left behind by an app that is gone.
            io::ErrorKind::ConnectionRefused if is_socket(path).map_err(io)? => {
                std::fs::remove_file(path).map_err(io)?;
            }
            // Neither there nor gone: not ours to remove.
            _ => return Err(io(error)),
        },
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    let listener = UnixListener::bind(path).map_err(io)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(io)?;
    Ok(listener)
}

fn is_socket(path: &Path) -> io::Result<bool> {
    Ok(std::fs::symlink_metadata(path)?.file_type().is_socket())
}

/// Every call made on `listener`, accepted while the stream is polled from any executor. Must
/// be called on the tokio runtime.
pub fn calls(listener: UnixListener) -> impl Stream<Item = Call> + Unpin {
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(serve(stream, tx.clone()));
                }
                Err(error) => {
                    // Out of descriptors, say: the next one may do better.
                    tracing::warn!(%error, "a control connection was not accepted");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            if tx.is_closed() {
                return;
            }
        }
    });
    rx
}

async fn serve(stream: UnixStream, mut calls: mpsc::Sender<Call>) {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    loop {
        let request = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => return,
            Err(error) => return tracing::debug!(%error, "control connection lost"),
        };
        let (reply, answer) = oneshot::channel();
        if calls.send(Call { request, reply }).await.is_err() {
            return; // the app is going
        }
        let Ok(mut answer) = answer.await else { return };
        answer.push('\n');
        if let Err(error) = write.write_all(answer.as_bytes()).await {
            return tracing::debug!(%error, "control connection lost");
        }
    }
}

/// Ask the app on `path`, and wait for its reply.
pub fn call(path: &Path, request: &str) -> io::Result<String> {
    let mut stream = std::os::unix::net::UnixStream::connect(path)?;
    stream.write_all(format!("{request}\n").as_bytes())?;
    let mut reply = String::new();
    if io::BufReader::new(stream).read_line(&mut reply)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "TreeTerm closed the connection"));
    }
    Ok(reply.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    fn short_dir() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("tt").tempdir_in("/tmp").unwrap()
    }

    #[test]
    fn the_socket_is_beside_the_daemons() {
        assert_eq!(socket_path(Path::new("/tmp/treeterm-1/daemon.sock")), Path::new("/tmp/treeterm-1/app.sock"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn calls_are_answered_until_the_app_goes() {
        let dir = short_dir();
        let path = dir.path().join("sub/app.sock");
        let mut calls = calls(bind(&path).await.unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        let asked = { let path = path.clone(); tokio::task::spawn_blocking(move || call(&path, "hello")) };
        let received = calls.next().await.unwrap();
        assert_eq!(received.request, "hello");
        received.reply.send("hi".to_owned()).unwrap();
        assert_eq!(asked.await.unwrap().unwrap(), "hi");

        // A call left unanswered.
        let asked = { let path = path.clone(); tokio::task::spawn_blocking(move || call(&path, "hello")) };
        drop(calls.next().await.unwrap());
        assert_eq!(asked.await.unwrap().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn a_live_socket_is_left_alone_and_a_dead_one_replaced() {
        let dir = short_dir();
        let path = dir.path().join("app.sock");
        let live = bind(&path).await.unwrap();
        assert!(matches!(bind(&path).await, Err(BindError::InUse(_))));
        drop(live);
        assert!(path.exists(), "left behind");
        bind(&path).await.unwrap();

        // Not a socket at all.
        let file = dir.path().join("file");
        std::fs::write(&file, "kept").unwrap();
        let refused = bind(&file).await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "kept");
        // A path that cannot hold one.
        let refused = bind(&file.join("app.sock")).await.unwrap_err();
        assert!(matches!(refused, BindError::Io { .. }), "{refused}");
    }
}
