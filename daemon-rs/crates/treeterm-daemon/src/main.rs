use std::fs;
use std::process::ExitCode;
use std::time::Duration;

use treeterm_daemon::claim::{Claim, ClaimError, remove_pid, write_pid};
use treeterm_daemon::paths;
use treeterm_daemon::process::{self, OwnProcess, Process};
use treeterm_daemon::session_store::SessionStore;
use treeterm_daemon::{serve_session, socket_path};
use treeterm_proto::LAUNCHER_VARIABLES;

type Error = Box<dyn std::error::Error>;

/// How long a daemon that does not answer any more has to be gone.
const PATIENCE: Duration = Duration::from_secs(8);

fn main() -> ExitCode {
    for variable in LAUNCHER_VARIABLES {
        // SAFETY: no other thread runs yet.
        unsafe { std::env::remove_var(variable) };
    }
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "no runtime");
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "daemon failed");
            ExitCode::FAILURE
        }
    };
    // A command still running, or a connection nobody ends, does not keep the daemon.
    runtime.shutdown_background();
    code
}

async fn run() -> Result<(), Error> {
    let data = paths::data_dir();
    fs::create_dir_all(&data)?;
    fs::create_dir_all(paths::workspaces_dir())?;
    let pid_file = data.join("daemon.pid");

    let claim = match Claim::new(&socket_path::socket_path(), PATIENCE) {
        Ok(claim) => claim,
        Err(taken @ ClaimError::Taken(_)) => {
            tracing::info!(%taken, launcher = %process::launcher(), "daemon already running, exiting");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    write_pid(&pid_file)?;
    let store = SessionStore::new(paths::workspaces_dir());
    tracing::info!(
        pid = std::process::id(),
        launcher = %process::launcher(),
        over_ssh = std::env::var_os("SSH_CONNECTION").is_some(),
        socket = ?claim.path,
        "daemon listening"
    );

    let own = std::sync::Arc::new(OwnProcess::new(claim));
    let stop = async {
        match process::stop_signal().await {
            Ok(signal) => tracing::info!(signal, "asked to stop"),
            Err(error) => {
                tracing::error!(%error, "signals are not watched");
                std::future::pending::<()>().await;
            }
        }
    };
    let connections = own.connections()?;
    let served = serve_session(store, connections, Process::Own(own.clone()), stop).await;
    if let Err(error) = remove_pid(&pid_file) {
        tracing::warn!(%error, "the pid file is left behind");
    }
    tracing::info!("daemon exiting");
    Ok(served?)
}
