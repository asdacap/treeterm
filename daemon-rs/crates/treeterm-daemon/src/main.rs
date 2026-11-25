use std::fs;
use std::os::fd::RawFd;
use std::process::ExitCode;
use std::time::Duration;

use treeterm_daemon::claim::{Claim, ClaimError, remove_pid, write_pid};
use treeterm_daemon::handoff::{self, CHECK_ARG, RESUME_ARG};
use treeterm_daemon::paths;
use treeterm_daemon::process::{self, OwnProcess, Process};
use treeterm_daemon::session_store::SessionStore;
use treeterm_daemon::{DaemonConfig, mcp, serve_session, socket_path};
use treeterm_proto::LAUNCHER_VARIABLES;

type Error = Box<dyn std::error::Error>;

/// How long a daemon that does not answer any more has to be gone.
const PATIENCE: Duration = Duration::from_secs(8);

/// Where a daemon begins.
enum Start {
    Fresh,
    /// From the state in this descriptor, as another build did not end but became this one.
    Resumed(RawFd),
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let start = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [CHECK_ARG] => return check_handoff(),
        [mcp::ARG] => return mcp::run(),
        [RESUME_ARG, fd] => match fd.parse() {
            Ok(fd) => Start::Resumed(fd),
            Err(error) => {
                eprintln!("{RESUME_ARG} {fd}: {error}");
                return ExitCode::FAILURE;
            }
        },
        // Electron's launcher passed arguments nobody reads.
        _ => Start::Fresh,
    };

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
    let code = match runtime.block_on(run(start)) {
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

fn check_handoff() -> ExitCode {
    match handoff::check_stdin() {
        Ok(answer) => {
            println!("{answer}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(start: Start) -> Result<(), Error> {
    let data = paths::data_dir();
    fs::create_dir_all(&data)?;
    fs::create_dir_all(paths::workspaces_dir())?;
    let pid_file = data.join("daemon.pid");

    // As it is when the process starts: the file may be replaced later on.
    let program = std::env::current_exe()?;
    // Absolute: programs use it from other directories.
    let socket_path = std::path::absolute(socket_path::socket_path())?;
    let config = DaemonConfig { workspaces_dir: paths::workspaces_dir(), program, socket_path };
    let (claim, store) = match start {
        Start::Fresh => {
            let claim = match Claim::new(&socket_path::socket_path(), PATIENCE) {
                Ok(claim) => claim,
                Err(taken @ ClaimError::Taken(_)) => {
                    tracing::info!(%taken, launcher = %process::launcher(), "daemon already running, exiting");
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            write_pid(&pid_file)?;
            (claim, SessionStore::new(&config))
        }
        Start::Resumed(fd) => {
            // SAFETY: the daemon before this one left them open for it.
            let handed = unsafe { handoff::resume(fd) }?;
            let claim = unsafe { handed.claim() };
            (claim, process::take_over(handed, &config).await?)
        }
    };
    tracing::info!(
        pid = std::process::id(),
        launcher = %process::launcher(),
        over_ssh = std::env::var_os("SSH_CONNECTION").is_some(),
        resumed = matches!(start, Start::Resumed(_)),
        socket = ?claim.path,
        "daemon listening"
    );

    let own = std::sync::Arc::new(OwnProcess::new(claim, data)?);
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
