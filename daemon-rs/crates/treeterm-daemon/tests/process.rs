//! The daemon binary as a process: its socket, its end, and its replacement in place.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tonic::transport::{Channel, Endpoint, Uri};
use tonic::{Code, Streaming};
use treeterm_proto::PROTOCOL_GENERATION;
use treeterm_proto::treeterm::tree_term_daemon_client::TreeTermDaemonClient;
use treeterm_proto::treeterm::*;

type Client = TreeTermDaemonClient<Channel>;

const BINARY: &str = env!("CARGO_BIN_EXE_treeterm-daemon");

struct Daemon {
    home: tempfile::TempDir,
    process: Child,
}

impl Daemon {
    fn command(home: &Path) -> Command {
        let mut command = Command::new(BINARY);
        command
            .env("HOME", home)
            .env("ZDOTDIR", home)
            .env("PS1", "$ ")
            .env("TREETERM_SOCKET_PATH", home.join("d.sock"))
            .env("CLAUDECODE", "1")
            .env("TERM_PROGRAM", "Somebody Else")
            .env("KEPT_VARIABLE", "kept")
            .env_remove("RUST_LOG");
        command
    }

    async fn start() -> Self {
        let home = tempfile::Builder::new().prefix("ttp").tempdir_in("/tmp").unwrap();
        let log = std::fs::File::create(home.path().join("log")).unwrap();
        let process = Self::command(home.path())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let daemon = Self { home, process };
        daemon.client().await;
        daemon
    }

    fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("log")).unwrap()
    }

    /// A new connection, once the daemon answers.
    async fn client(&self) -> Client {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let socket = self.path("d.sock");
            let channel = Endpoint::try_from("http://daemon.invalid")
                .unwrap()
                .connect_with_connector(tower::service_fn(move |_: Uri| {
                    let socket = socket.clone();
                    async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(socket).await?)) }
                }))
                .await;
            if let Ok(channel) = channel {
                let mut client = TreeTermDaemonClient::new(channel);
                if client.get_daemon_info(Empty {}).await.is_ok() {
                    return client;
                }
            }
            assert!(Instant::now() < deadline, "no answer; log:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn signal(&self, signal: &str) {
        let sent = Command::new("kill").args([signal, &self.process.id().to_string()]).status().unwrap();
        assert!(sent.success());
    }

    async fn ended(&mut self) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status.code().unwrap_or_else(|| panic!("{status}; log:\n{}", self.log()));
            }
            assert!(Instant::now() < deadline, "still running; log:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Replace it by a copy of itself, and connect to that.
    async fn upgrade(&self, name: &str) -> Client {
        let copy = self.path(name);
        std::fs::copy(BINARY, &copy).unwrap();
        let before = self.log().matches("\"resumed\":true").count();
        let request = UpgradeRequest { binary_path: copy.to_string_lossy().into_owned() };
        self.client().await.upgrade(request).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.log().matches("\"resumed\":true").count() == before {
            assert!(Instant::now() < deadline, "not replaced; log:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.client().await
    }
}

impl Drop for Daemon {
    /// Its shells end with it, before their home is removed: they write their history there.
    fn drop(&mut self) {
        if let Ok(None) = self.process.try_wait() {
            self.signal("-TERM");
            let deadline = Instant::now() + Duration::from_secs(8);
            while matches!(self.process.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.process.kill().ok();
        self.process.wait().ok();
    }
}

struct Attached {
    input: mpsc::Sender<PtyInput>,
    output: Streaming<PtyOutput>,
    seen: String,
}

impl Attached {
    async fn to(client: &mut Client, pty: &str) -> Self {
        let (input, rx) = mpsc::channel(16);
        let start = PtyStartData { session_id: pty.to_owned(), kind: PtyAttachKind::Background.into() };
        input.send(PtyInput { input: Some(pty_input::Input::Start(start)) }).await.unwrap();
        let output = client.pty_stream(tokio_stream::wrappers::ReceiverStream::new(rx)).await.unwrap().into_inner();
        Self { input, output, seen: String::new() }
    }

    async fn send(&self, text: &str) {
        let write = PtyWriteData { data: text.as_bytes().to_vec() };
        self.input.send(PtyInput { input: Some(pty_input::Input::Write(write)) }).await.unwrap();
    }

    /// Read until `done`, or the program exits: its exit code.
    async fn read(&mut self, done: impl Fn(&str) -> bool) -> Option<i32> {
        let reading = async {
            while !done(&self.seen) {
                match self.output.message().await.unwrap().and_then(|message| message.output) {
                    Some(pty_output::Output::Data(data)) => self.seen.push_str(&String::from_utf8_lossy(&data.data)),
                    Some(pty_output::Output::Exit(exit)) => return Some(exit.exit_code),
                    Some(_) => {}
                    None => panic!("the stream ended"),
                }
            }
            None
        };
        match tokio::time::timeout(Duration::from_secs(30), reading).await {
            Ok(exit) => exit,
            Err(_) => panic!("only saw {:?}", &self.seen[self.seen.len().saturating_sub(2000)..]),
        }
    }

    async fn until(&mut self, text: &str) {
        assert_eq!(self.read(|seen| seen.contains(text)).await, None, "exited");
    }
}

async fn create(client: &mut Client, daemon: &Daemon) -> String {
    let request = CreatePtyRequest {
        cwd: daemon.home.path().to_string_lossy().into_owned(),
        handle: Some("handle-1".into()),
        cols: Some(100),
        rows: Some(30),
        ..CreatePtyRequest::default()
    };
    client.create_pty(request).await.unwrap().into_inner().session_id
}

async fn exec(client: &mut Client, cwd: &Path, script: &str) -> (mpsc::Sender<ExecInput>, Streaming<ExecOutput>) {
    let (input, rx) = mpsc::channel(4);
    let start = ExecStart {
        cwd: cwd.to_string_lossy().into_owned(),
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        env: HashMap::new(),
        timeout_ms: None,
    };
    input.send(ExecInput { input: Some(exec_input::Input::Start(start)) }).await.unwrap();
    let output = client.exec_stream(tokio_stream::wrappers::ReceiverStream::new(rx)).await.unwrap().into_inner();
    (input, output)
}

async fn stdout(mut output: Streaming<ExecOutput>) -> String {
    let mut seen = String::new();
    while let Some(message) = output.message().await.unwrap() {
        match message.output {
            Some(exec_output::Output::Stdout(data)) => seen.push_str(&String::from_utf8_lossy(&data.data)),
            Some(exec_output::Output::Result(_)) => break,
            _ => {}
        }
    }
    seen
}

fn pid_file(daemon: &Daemon) -> String {
    std::fs::read_to_string(daemon.path(".treeterm/daemon.pid")).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_daemon_leaves_the_first_alone() {
    let daemon = Daemon::start().await;
    let session = daemon.client().await.lock_session(LockSessionRequest { ttl_ms: None }).await.unwrap().into_inner();
    for remove_socket_first in [false, true] {
        if remove_socket_first {
            // As the app's script does when it takes the daemon for dead.
            std::fs::remove_file(daemon.path("d.sock")).unwrap();
        }
        let mut second = Daemon::command(daemon.home.path()).stdout(Stdio::piped()).spawn().unwrap();
        let status = second.wait().unwrap();
        let mut said = String::new();
        second.stdout.take().unwrap().read_to_string(&mut said).unwrap();
        assert!(status.success() && said.contains("already running"), "{status} {said}");
        assert!(said.contains("launcher"), "{said}");
        assert_eq!(pid_file(&daemon), daemon.process.id().to_string());
        // It puts its socket back.
        let mut client = daemon.client().await;
        let again = client.lock_session(LockSessionRequest { ttl_ms: None }).await.unwrap().into_inner();
        assert_eq!(again.session.unwrap().id, session.session.clone().unwrap().id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminated_daemon_says_so_and_cleans_up() {
    let mut daemon = Daemon::start().await;
    let mut client = daemon.client().await;
    create(&mut client, &daemon).await;
    // A client that keeps watching does not keep the daemon.
    let mut watch =
        client.session_watch(SessionWatchRequest { listener_id: "l".into() }).await.unwrap().into_inner();
    watch.message().await.unwrap().unwrap();
    // The terminal it was started from going away is no reason to end.
    daemon.signal("-HUP");
    tokio::time::sleep(Duration::from_millis(300)).await;
    daemon.client().await;

    daemon.signal("-TERM");
    assert_eq!(daemon.ended().await, 0);
    let log = daemon.log();
    for expected in ["SIGHUP ignored", "asked to stop", "SIGTERM", "daemon exiting", "\"launcher\":"] {
        assert!(log.contains(expected), "{expected}: {log}");
    }
    assert!(!daemon.path("d.sock").exists());
    assert!(!daemon.path(".treeterm/daemon.pid").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_is_started_while_the_one_before_is_still_ending() {
    let mut daemon = Daemon::start().await;
    let mut client = daemon.client().await;
    let pty = create(&mut client, &daemon).await;
    let mut attached = Attached::to(&mut client, &pty).await;
    // A program that has to be killed, five seconds after it was asked.
    attached.send("exec sh -c 'trap \"\" TERM HUP; echo deaf-$((40+2)); while :; do sleep 1; done'\n").await;
    attached.until("deaf-42").await;
    let before = client.lock_session(LockSessionRequest { ttl_ms: None }).await.unwrap().into_inner().session.unwrap();
    daemon.signal("-TERM");
    let gone = Instant::now() + Duration::from_secs(2);
    while daemon.path("d.sock").exists() {
        assert!(Instant::now() < gone);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(daemon.process.try_wait().unwrap().is_none(), "still ending");
    let next = Daemon::command(daemon.home.path()).stdout(Stdio::null()).spawn().unwrap();
    assert_eq!(daemon.ended().await, 0);
    daemon.process = next;
    let mut client = daemon.client().await;
    let now = client.lock_session(LockSessionRequest { ttl_ms: None }).await.unwrap().into_inner().session.unwrap();
    assert_ne!(now.id, before.id);
    assert_eq!(pid_file(&daemon), daemon.process.id().to_string(), "not removed by the one before");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_asked_to_shut_down_cleans_up() {
    let mut daemon = Daemon::start().await;
    let mut client = daemon.client().await;
    create(&mut client, &daemon).await;
    client.shutdown(Empty {}).await.unwrap();
    assert_eq!(daemon.ended().await, 0);
    assert!(!daemon.path("d.sock").exists());
    assert!(!daemon.path(".treeterm/daemon.pid").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_it_starts_is_its_launchers() {
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;
    let script = "echo [$CLAUDECODE][$TERM_PROGRAM][$KEPT_VARIABLE]";
    let (_input, output) = exec(&mut client, daemon.home.path(), script).await;
    assert_eq!(stdout(output).await.trim(), "[][][kept]");
    let pty = create(&mut client, &daemon).await;
    let mut attached = Attached::to(&mut client, &pty).await;
    attached.send(&format!("{script}\n")).await;
    attached.until("[][][kept]").await;
    let info = client.get_daemon_info(Empty {}).await.unwrap().into_inner();
    assert_eq!(info.protocol_generation, PROTOCOL_GENERATION);
    assert_eq!(info.binary_sha256.len(), 64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_daemon_goes_on_with_its_terminals() {
    let mut daemon = Daemon::start().await;
    let mut client = daemon.client().await;
    let refs = vec![WorkspaceRef { id: "w1".into(), path: "/w1".into() }];
    let update = UpdateSessionRequest { sender_id: Some("test".into()), expected_version: None, workspace_refs: refs };
    let session = client.update_session(update).await.unwrap().into_inner();
    let pty = create(&mut client, &daemon).await;
    let mut attached = Attached::to(&mut client, &pty).await;
    // More than is kept verbatim, and a full-screen program's screen.
    attached.send("KEPT=forty-two; i=0; while [ $i -lt 9000 ]; do i=$((i+1)); echo \"old $i 0123456789012345678901234567890123456789012345678901234567890123456789\"; done; echo old-$((40+2))\n").await;
    attached.until("old-42").await;
    // Output goes on while the daemon is replaced, and none of it is lost.
    attached.send("(i=0; while [ $i -lt 400 ]; do i=$((i+1)); echo \"new <$i>\"; sleep 0.005; done; echo new-$((40+2))) & \n").await;
    attached.until("new <40>").await;

    let pid = daemon.process.id();
    // The socket it hands over is one it had to put back.
    std::fs::remove_file(daemon.path("d.sock")).unwrap();
    let mut client = daemon.upgrade("one").await;
    assert_eq!(pid_file(&daemon), pid.to_string());
    let mut attached = Attached::to(&mut client, &pty).await;
    attached.until("new-42").await;
    let seen = std::mem::take(&mut attached.seen);
    let mut at = 0;
    for i in 1..=400 {
        let line = format!("new <{i}>");
        at += seen[at..].find(&line).unwrap_or_else(|| panic!("{line} is lost"));
    }
    assert!(seen.contains("old 100 01"), "its scrollback goes back beyond what is kept verbatim");
    attached.send("echo it-is-$KEPT\n").await;
    attached.until("it-is-forty-two").await;

    let mut watch =
        client.session_watch(SessionWatchRequest { listener_id: "l".into() }).await.unwrap().into_inner();
    let now = watch.message().await.unwrap().unwrap().session.unwrap();
    assert_eq!((&now.id, now.version, &now.workspace_refs), (&session.id, session.version, &session.workspace_refs));
    // The handle finds the same PTY, and a new one gets an id of its own.
    assert_eq!(create(&mut client, &daemon).await, pty);
    let request = CreatePtyRequest { cwd: "/tmp".into(), ..CreatePtyRequest::default() };
    let other = client.create_pty(request).await.unwrap().into_inner().session_id;
    assert!(other.ends_with("-2"), "{other}");

    // Once more, then its program exits: this daemon is its parent still.
    drop(watch);
    let mut client = daemon.upgrade("two").await;
    let mut attached = Attached::to(&mut client, &pty).await;
    attached.until("it-is-forty-two").await;
    attached.send("exit 3\n").await;
    assert_eq!(attached.read(|_| false).await, Some(3));

    // It still is the only one, and ends as one started fresh.
    let second = Daemon::command(daemon.home.path()).stdout(Stdio::null()).status().unwrap();
    assert!(second.success());
    daemon.client().await;
    daemon.signal("-TERM");
    assert_eq!(daemon.ended().await, 0);
    assert!(!daemon.path("d.sock").exists() && !daemon.path(".treeterm/daemon.pid").exists());
    let left: Vec<_> = std::fs::read_dir(daemon.path(".treeterm"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("handoff"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_that_cannot_go_on_changes_nothing() {
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;
    let pty = create(&mut client, &daemon).await;
    let mut attached = Attached::to(&mut client, &pty).await;
    for (binary, why) in [("/nonexistent/daemon", "cannot be run"), ("/usr/bin/true", "cannot go on")] {
        let refused = client.upgrade(UpgradeRequest { binary_path: binary.into() }).await.unwrap_err();
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert!(refused.message().contains(why), "{}", refused.message());
    }
    attached.send("echo still-$((40+2))\n").await;
    attached.until("still-42").await;

    // Nor while a command runs.
    let (_input, output) = exec(&mut client, daemon.home.path(), "sleep 14; echo done").await;
    let refused = client.upgrade(UpgradeRequest { binary_path: BINARY.into() }).await.unwrap_err();
    assert!(refused.message().contains("still running"), "{}", refused.message());
    assert_eq!(stdout(output).await.trim(), "done");
    attached.send("echo and-$((40+2))\n").await;
    attached.until("and-42").await;
}

/// An AI agent's end of `treeterm-daemon mcp`.
struct Agent {
    process: Child,
    answers: std::sync::mpsc::Receiver<String>,
}

impl Agent {
    fn start(daemon: &Daemon) -> Self {
        let mut process = Daemon::command(daemon.home.path())
            .arg("mcp")
            .env("TREETERM_WORKSPACE_ID", "ws-1")
            .env("TREETERM_TAB_ID", "tab-1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(process.stdout.take().unwrap());
        let (tx, answers) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines() {
                if tx.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        Self { process, answers }
    }

    fn say(&mut self, line: &str) {
        writeln!(self.process.stdin.as_mut().unwrap(), "{line}").unwrap();
    }

    fn answer(&self) -> String {
        tokio::task::block_in_place(|| self.answers.recv_timeout(Duration::from_secs(20)).expect("an answer"))
    }

    /// Closes its end: the server ends.
    fn close(mut self) {
        drop(self.process.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "still running");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "{status}");
    }
}

/// An app that answers `calls` calls with who asked and what.
async fn answering_app(client: &mut Client, calls: usize) -> tokio::task::JoinHandle<()> {
    let (answers, rx) = mpsc::channel(16);
    let mut events =
        client.serve_calls(tokio_stream::wrappers::ReceiverStream::new(rx)).await.unwrap().into_inner();
    tokio::spawn(async move {
        let mut answered = 0;
        while answered < calls {
            let event = events.message().await.unwrap().unwrap();
            let answer = match event.event.unwrap() {
                call_event::Event::Ring(Empty {}) => call_answer::Answer::Taken(Empty {}),
                call_event::Event::Request(request) => {
                    answered += 1;
                    let body = String::from_utf8(request.body).unwrap();
                    let reply = format!("{}/{} said\n{body}", request.workspace_id, request.tab_id);
                    call_answer::Answer::Reply(CallReply { body: reply.into_bytes() })
                }
            };
            answers.send(CallAnswer { id: event.id, answer: Some(answer) }).await.unwrap();
        }
        // Until the reply was read.
        answers.closed().await;
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_asks_the_app_through_its_daemon() {
    let daemon = Daemon::start().await;
    let mut client = daemon.client().await;
    let mut watch =
        client.session_watch(SessionWatchRequest { listener_id: "l".into() }).await.unwrap().into_inner();
    let session = watch.message().await.unwrap().unwrap().session.unwrap();
    assert_eq!(Path::new(&session.daemon_program).file_name(), Path::new(BINARY).file_name());
    assert_eq!(Path::new(&session.daemon_socket), daemon.path("d.sock"));
    drop(watch);

    let mut agent = Agent::start(&daemon);
    let request = r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#;
    agent.say(request);
    let answer = agent.answer();
    assert!(answer.contains(r#""id":7"#) && answer.contains("No TreeTerm app is connected"), "{answer}");

    let app = answering_app(&mut client, 2).await;
    agent.say(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    agent.say("");
    agent.say(request);
    assert_eq!(agent.answer(), format!("ws-1/tab-1 said {request}"), "on a line of its own");
    agent.say("nonsense");
    let answer = agent.answer();
    assert!(answer.contains("-32700") && answer.contains(r#""id":null"#), "{answer}");
    let other = r#"{"id":"x","method":"ping"}"#;
    agent.say(other);
    assert_eq!(agent.answer(), format!("ws-1/tab-1 said {other}"));
    app.abort();

    // The agent's server outlives the daemon it started with.
    let mut client = daemon.upgrade("next").await;
    let app = answering_app(&mut client, 1).await;
    agent.say(request);
    assert_eq!(agent.answer(), format!("ws-1/tab-1 said {request}"));
    app.abort();
    agent.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_without_a_daemon_is_told() {
    let mut daemon = Daemon::start().await;
    daemon.signal("-TERM");
    daemon.ended().await;
    let mut agent = Agent::start(&daemon);
    agent.say(r#"{"id":1,"method":"ping"}"#);
    let answer = agent.answer();
    assert!(answer.contains(r#""code":-32000"#) && answer.contains("daemon does not answer on"), "{answer}");
    agent.close();
}
