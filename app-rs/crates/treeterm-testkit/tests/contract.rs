//! The core daemon client against a real in-process daemon.

use futures::StreamExt;
use treeterm_core::daemon::DaemonConnection;
use treeterm_core::local_daemon::{DaemonStart, LocalDaemonError, LocalDaemonSpec, ensure_running};
use treeterm_core::rt::Rt;
use treeterm_core::transport::ConnectError;
use treeterm_proto::treeterm::file_watch_event::State;
use treeterm_testkit::TestDaemon;

fn rt() -> Rt {
    Rt::new(tokio::runtime::Handle::current())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_watch_starts_with_the_current_session() {
    let daemon = TestDaemon::start();
    let conn = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();

    let mut watch = conn.watch_session("listener-1");
    let first = watch.next().await.unwrap().unwrap();
    let session = first.session.unwrap();
    assert_eq!(session.version, 1);
    assert!(session.workspace_refs.is_empty());
    assert_eq!(session.workspace_data_dir, daemon.workspaces_dir().to_string_lossy());
    assert_eq!(session.daemon_program, treeterm_testkit::TEST_PROGRAM);
    assert_eq!(session.daemon_socket, daemon.socket_path().to_string_lossy());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_are_served_while_the_subscription_is_held() {
    use treeterm_core::transport::{connect_unix, daemon_client};
    use treeterm_proto::treeterm::CallRequest;
    let daemon = TestDaemon::start();
    let conn = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();
    let caller = daemon_client(connect_unix(daemon.socket_path()).await.unwrap());
    let call = |body: &'static str| {
        let mut caller = caller.clone();
        let request = CallRequest { workspace_id: "w".into(), tab_id: "t".into(), body: body.into() };
        tokio::spawn(async move { caller.call_app(request).await.map(|reply| reply.into_inner().body) })
    };
    assert_eq!(call("nobody").await.unwrap().unwrap_err().code(), tonic::Code::Unavailable);

    let mut calls = conn.serve_calls();
    // Until it is served: the stream opens in its own time.
    let (asked, first) = loop {
        let asked = call("one");
        tokio::select! {
            first = calls.next() => break (asked, first.unwrap().unwrap()),
            () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
        }
    };
    assert_eq!((first.request.workspace_id.as_str(), first.request.body.as_slice()), ("w", b"one".as_slice()));
    let second = call("two");
    let call_two = calls.next().await.unwrap().unwrap();
    call_two.answer(b"2".to_vec());
    assert_eq!(second.await.unwrap().unwrap(), b"2");
    first.answer(b"1".to_vec());
    assert_eq!(asked.await.unwrap().unwrap(), b"1");

    // Not served any more, with one call unanswered.
    let left = call("three");
    let unanswered = calls.next().await.unwrap().unwrap();
    drop((calls, unanswered));
    assert_eq!(left.await.unwrap().unwrap_err().code(), tonic::Code::Aborted);
    assert_eq!(call("four").await.unwrap().unwrap_err().code(), tonic::Code::Unavailable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_watch_reports_present_then_absent_files() {
    let daemon = TestDaemon::start();
    std::fs::write(daemon.workspaces_dir().join("ws-1.json"), b"{}").unwrap();
    let conn = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();
    let scope = daemon.workspaces_dir().to_string_lossy().into_owned();

    let mut present = conn.watch_file(&scope, "ws-1.json");
    match present.next().await.unwrap().unwrap().state.unwrap() {
        State::Present(file) => {
            assert_eq!(file.content, b"{}");
            assert_eq!(file.sha256.len(), 64);
        }
        State::Absent(_) => panic!("expected the file to be present"),
    }

    let mut absent = conn.watch_file(&scope, "missing.json");
    assert!(matches!(
        absent.next().await.unwrap().unwrap().state.unwrap(),
        State::Absent(_)
    ));
}

/// Electron's `grpcByteCounter.ts`: a connection counts the size of each response message,
/// not the HTTP/2 and gRPC framing around it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_counts_the_size_of_each_response_message() {
    use prost::Message as _;
    use treeterm_core::pty::CreatePty;
    use treeterm_proto::treeterm::{CreatePtyResponse, ListPtySessionsResponse};
    let daemon = TestDaemon::start();
    let conn = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();
    let received = conn.received().clone();
    // The handshakes' SETTINGS frames carry no message.
    assert_eq!(received.total(), 0);
    // Nor do a response's headers, message prefix and trailers.
    assert!(conn.list_pty_sessions().await.unwrap().unwrap().is_empty());
    assert_eq!(received.total(), 0);

    let mut env = std::collections::HashMap::new();
    env.insert("ZDOTDIR".to_owned(), daemon.root().to_string_lossy().into_owned());
    let session_id = conn
        .create_pty(CreatePty {
            cwd: daemon.root().to_string_lossy().into_owned(),
            env,
            ..CreatePty::default()
        })
        .await
        .unwrap()
        .unwrap();
    let created = CreatePtyResponse { session_id: session_id.clone() }.encoded_len() as u64;
    assert!(created > 0);
    assert_eq!(received.total(), created);

    let sessions = conn.list_pty_sessions().await.unwrap().unwrap();
    assert_eq!(sessions.len(), 1);
    let listed = ListPtySessionsResponse { sessions }.encoded_len() as u64;
    assert_eq!(received.total(), created + listed);

    // A streamed message counts the same way.
    let mut watch = conn.watch_session("listener-1");
    let first = watch.next().await.unwrap().unwrap();
    let total = created + listed + first.encoded_len() as u64;
    assert_eq!(received.total(), total);
    drop(watch);

    conn.kill_pty(&session_id).await.unwrap().unwrap();
    assert_eq!(received.total(), total);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_a_missing_socket_fails_loudly() {
    let missing = std::path::Path::new("/tmp/treeterm-no-such-daemon.sock");
    let result = DaemonConnection::open(&rt(), missing).await.unwrap();
    assert!(matches!(result, Err(ConnectError::SocketMissing(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_running_reuses_a_live_daemon() {
    let daemon = TestDaemon::start();
    let spec = LocalDaemonSpec {
        socket_path: daemon.socket_path().to_owned(),
        binary: daemon.root().join("never-spawned"),
        log_path: daemon.root().join("daemon.log"),
        pid_file: daemon.root().join("daemon.pid"),
    };
    assert_eq!(ensure_running(&spec).await.unwrap(), DaemonStart::AlreadyRunning);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_running_clears_stale_state_before_spawning() {
    let dir = tempfile::Builder::new().prefix("tt").tempdir_in("/tmp").unwrap();
    let spec = LocalDaemonSpec {
        socket_path: dir.path().join("d.sock"),
        binary: dir.path().join("no-such-daemon"),
        log_path: dir.path().join("daemon.log"),
        pid_file: dir.path().join("daemon.pid"),
    };
    std::fs::write(&spec.pid_file, "999999").unwrap();
    drop(std::os::unix::net::UnixListener::bind(&spec.socket_path).unwrap());
    let result = ensure_running(&spec).await;
    assert!(matches!(result, Err(LocalDaemonError::BinaryMissing(_))));
    assert!(!spec.pid_file.exists());
    assert!(!spec.socket_path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_running_leaves_a_daemon_that_does_not_answer_alone() {
    let dir = tempfile::Builder::new().prefix("tt").tempdir_in("/tmp").unwrap();
    let spec = LocalDaemonSpec {
        socket_path: dir.path().join("d.sock"),
        binary: dir.path().join("no-such-daemon"),
        log_path: dir.path().join("daemon.log"),
        pid_file: dir.path().join("daemon.pid"),
    };
    std::fs::write(&spec.pid_file, "999999").unwrap();
    // It accepts nothing.
    let _wedged = std::os::unix::net::UnixListener::bind(&spec.socket_path).unwrap();
    let result = ensure_running(&spec).await;
    assert!(matches!(result, Ok(DaemonStart::AlreadyRunning)), "{result:?}");
    assert!(spec.pid_file.exists() && spec.socket_path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_tells_its_protocol_and_one_inside_a_program_is_not_replaced() {
    use treeterm_core::daemon::DaemonBuild;
    let daemon = TestDaemon::start();
    let conn = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();
    let build = conn.daemon_build().await.unwrap().unwrap();
    assert_eq!(
        build,
        DaemonBuild::Known { generation: treeterm_proto::PROTOCOL_GENERATION, binary_sha256: String::new() }
    );
    assert!(build.is_compatible());
    assert!(!DaemonBuild::BeforeGenerations.is_compatible());
    let refused = conn.upgrade_daemon("/usr/bin/true").await.unwrap().unwrap_err();
    assert!(refused.to_string().contains("inside another program"), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pty_in_a_missing_directory_is_refused() {
    let daemon = TestDaemon::start();
    let conn = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();
    let params = treeterm_core::pty::CreatePty { cwd: "/nonexistent/dir".into(), ..Default::default() };
    let refused = conn.create_pty(params).await.unwrap().unwrap_err();
    assert!(refused.to_string().contains("/nonexistent/dir"), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn body_writes_are_compare_and_swap() {
    use treeterm_core::wire::stable_json::sha256_hex;
    use treeterm_core::workspace_io::{BodyWrite, Expected};
    let daemon = TestDaemon::start();
    let conn = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();
    let dir = daemon.workspaces_dir().to_string_lossy().into_owned();

    let first = conn.write_body(&dir, "w.json", "one".into(), Expected::Absent).await.unwrap().unwrap();
    assert_eq!(first, BodyWrite::Written);
    let again = conn.write_body(&dir, "w.json", "two".into(), Expected::Absent).await.unwrap().unwrap();
    assert_eq!(again, BodyWrite::Conflict);
    let stale = conn
        .write_body(&dir, "w.json", "two".into(), Expected::Sha(sha256_hex("zzz")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stale, BodyWrite::Conflict);
    let next = conn
        .write_body(&dir, "w.json", "two".into(), Expected::Sha(sha256_hex("one")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next, BodyWrite::Written);
    assert_eq!(std::fs::read_to_string(daemon.workspaces_dir().join("w.json")).unwrap(), "two");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_lock_is_held_per_connection() {
    use std::time::Duration;
    use treeterm_core::daemon::SessionLockResult;
    let daemon = TestDaemon::start();
    let a = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();
    let b = DaemonConnection::open(&rt(), daemon.socket_path()).await.unwrap().unwrap();

    let locked = a.lock_session(Duration::from_secs(60)).await.unwrap().unwrap();
    assert!(matches!(locked, SessionLockResult::Acquired(ref s) if s.lock.is_some()));
    let other = b.lock_session(Duration::from_secs(60)).await.unwrap().unwrap();
    assert!(matches!(other, SessionLockResult::HeldElsewhere(_)));
    // Another connection's update is rejected while the lock is held.
    let rejected = b.update_session(vec![], None, "b").await.unwrap().unwrap();
    assert_eq!(rejected.version, match locked { SessionLockResult::Acquired(s) => s.version, _ => unreachable!() });

    let unlocked = a.unlock_session().await.unwrap().unwrap();
    assert!(unlocked.lock.is_none());
    assert!(matches!(
        b.lock_session(Duration::from_secs(60)).await.unwrap().unwrap(),
        SessionLockResult::Acquired(_)
    ));
    assert!(b.force_unlock_session().await.unwrap().unwrap().lock.is_none());
}
