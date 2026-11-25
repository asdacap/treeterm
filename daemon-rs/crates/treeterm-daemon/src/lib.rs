//! TreeTerm daemon as a library: `serve` runs the gRPC service on a bound Unix listener.
//!
//! The `treeterm-daemon` binary (`main.rs`) owns process concerns — pid file, socket
//! path, signals. Keeping them out of here lets test harnesses (e.g. the native app's
//! testkit) run a real daemon in-process on a temporary socket and data directory.

pub mod calls;
pub mod claim;
pub mod connection_id;
mod exec_manager;
pub mod file_watcher;
pub mod filesystem;
mod grpc_server;
pub mod handoff;
pub mod mcp;
pub mod paths;
pub mod process;
pub mod pty_manager;
pub mod session_store;
pub mod socket_path;
pub mod terminal_state;

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio_stream::{Stream, StreamExt as _};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::Server;
use treeterm_proto::treeterm::tree_term_daemon_server::TreeTermDaemonServer;

use crate::process::Process;
use crate::session_store::SessionStore;

/// Largest gRPC message either side may send.
pub const MAX_MESSAGE_SIZE: usize = 8 * 1024 * 1024;

/// How long open connections have to end once the daemon stops.
const CONNECTIONS_TIMEOUT: Duration = Duration::from_secs(2);

/// What the daemon tells clients of itself, in `Session`.
pub struct DaemonConfig {
    /// Holding the per-workspace JSON files (`workspace_data_dir`).
    pub workspaces_dir: PathBuf,
    /// Its binary, for `mcp` (`daemon_program`).
    pub program: PathBuf,
    /// Where it listens (`daemon_socket`).
    pub socket_path: PathBuf,
}

/// Serve a new daemon inside this program on `listener` until `shutdown` resolves (or a client
/// asks for it), then kill all PTYs.
pub async fn serve(
    config: DaemonConfig,
    listener: UnixListener,
    shutdown: impl Future<Output = ()>,
) -> Result<(), tonic::transport::Error> {
    let store = SessionStore::new(&config);
    serve_session(store, UnixListenerStream::new(listener), Process::Embedded, shutdown).await
}

/// [`serve`], for a session that may be another daemon's handed over.
pub async fn serve_session(
    session_store: SessionStore,
    connections: impl Stream<Item = std::io::Result<UnixStream>>,
    process: Process,
    shutdown: impl Future<Output = ()>,
) -> Result<(), tonic::transport::Error> {
    session_store.start_heartbeat();

    let (stop, stopping) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let file_watcher = file_watcher::FileWatcher::new(Duration::from_secs(2));
    let svc = grpc_server::DaemonService::new(session_store.clone(), file_watcher, process.clone(), stop.clone());

    let stopped = stopping.clone();
    let shutdown = async move {
        tokio::select! {
            () = shutdown => {}
            () = stop.notified() => {}
        }
        tracing::info!("shutting down");
        if let Process::Own(own) = &process {
            own.stop_listening();
        }
        session_store.shutdown().await;
        stopped.notify_one();
    };

    // Each accepted socket carries its own connection id (see `connection_id`).
    let incoming = connections
        .map(|stream| stream.map(connection_id::IdentifiedStream::new));

    let server = Server::builder()
        .add_service(
            TreeTermDaemonServer::new(svc)
                .max_decoding_message_size(MAX_MESSAGE_SIZE)
                .max_encoding_message_size(MAX_MESSAGE_SIZE),
        )
        .serve_with_incoming_shutdown(incoming, shutdown);
    tokio::select! {
        result = server => result,
        // A client's streams may stay open for ever.
        () = async {
            stopping.notified().await;
            tokio::time::sleep(CONNECTIONS_TIMEOUT).await;
        } => Ok(()),
    }
}
