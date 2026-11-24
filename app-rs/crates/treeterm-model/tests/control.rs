//! `treeterm agent`'s requests against an app and a real in-process daemon.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};
use treeterm_core::local_daemon::LocalDaemonSpec;
use treeterm_core::settings::{self, Settings};
use treeterm_model::app_store::AppStore;
use treeterm_model::control;
use treeterm_model::settings_store::SettingsStore;
use treeterm_proto::treeterm::WorkspaceRef;

mod common;
use common::{Harness, harness, wait_until_app};

/// Away from the real home, where the worktree registry is (see `app_store.rs`).
fn isolated_home() -> &'static Path {
    ISOLATED_HOME.get_or_init(|| {
        let home = tempfile::Builder::new().prefix("tt-home").tempdir_in("/tmp").unwrap().keep();
        // SAFETY: set once, before this test binary starts a daemon, a runtime or any other
        // thread that reads the environment.
        unsafe { std::env::set_var("HOME", &home) };
        // SAFETY: registers a plain `extern "C" fn` that captures nothing.
        let registered = unsafe { libc::atexit(remove_isolated_home) };
        assert_eq!(registered, 0, "atexit failed; {home:?} would be left behind");
        home
    })
}

static ISOLATED_HOME: OnceLock<PathBuf> = OnceLock::new();

/// Runs at exit (libtest exits the process once the tests are done).
extern "C" fn remove_isolated_home() {
    let Some(home) = ISOLATED_HOME.get() else { return };
    if let Err(error) = std::fs::remove_dir_all(home) {
        eprintln!("cannot remove the isolated HOME {home:?}: {error}");
    }
}

/// The agent: idle at `ready-42`, then for each line it reads working (its title spins) until
/// it says what it read. `ask` makes it wait for the user.
const AGENT: &str = r#"sh -c 'stty -echo; echo ready-$((40+2)); while read line; do printf "\033]0;spin\007"; sleep 1; echo "got <$line>"; printf "\033]0;\007"; done'"#;

const RULES: &str = r#"
    id = "sh"
    [[rules]]
    id = "spinner"
    state = "working"
    priority = 3
    region = "osc_title"
    contains = ["spin"]
    [[rules]]
    id = "question"
    state = "blocked"
    priority = 2
    contains = ["got <ask>"]
    [[rules]]
    id = "ready"
    state = "idle"
    contains = ["ready-42"]
"#;

struct App {
    app: Entity<AppStore>,
    /// A git repository with a workspace on it.
    parent: String,
    _dir: tempfile::TempDir,
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn app(cx: &mut TestAppContext, h: &Harness) -> App {
    let dir = tempfile::Builder::new().prefix("tt").tempdir_in("/tmp").unwrap();
    std::fs::create_dir(dir.path().join("agent-detection")).unwrap();
    std::fs::write(dir.path().join("agent-detection/sh.toml"), RULES).unwrap();
    let mut chosen: Settings = settings::from_value(json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B", "command": AGENT, "isDefault": true,
            "enableSandbox": false, "allowNetwork": true, "backgroundColor": "#1a1a24",
            "disableScrollbar": false, "keepOnExit": true
        }]},
        "globalDefaultApplicationId": "aiharness-bot"
    }))
    .unwrap();
    // Only the rules tell its state.
    chosen.terminal_analyzer.model = String::new();
    chosen.terminal_analyzer.idle_debounce = Duration::from_millis(200);
    chosen.terminal_analyzer.idle_debounce_unread = Duration::from_millis(200);
    settings::save(dir.path(), &chosen).unwrap();

    let repo = h.daemon.root().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".gitignore"), ".worktrees\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "init"]);
    let body = json!({
        "name": "repo", "status": "active", "isGitRepo": true, "isWorktree": false, "gitBranch": "main",
        "gitRootPath": repo, "appStates": {}, "metadata": {}, "createdAt": 1, "lastActivity": 1, "parentHash": ""
    });
    std::fs::write(h.daemon.workspaces_dir().join("ws-repo.json"), body.to_string()).unwrap();
    let refs = vec![WorkspaceRef { id: "ws-repo".into(), path: repo.to_string_lossy().into_owned() }];
    futures::executor::block_on(h.conn.update_session(refs, None, "test-writer")).unwrap().unwrap();

    let spec = LocalDaemonSpec {
        socket_path: h.daemon.socket_path().to_owned(),
        binary: dir.path().join("never-spawned"),
        log_path: dir.path().join("daemon.log"),
        pid_file: dir.path().join("daemon.pid"),
    };
    let path = dir.path().to_owned();
    let store = cx.new(|cx| SettingsStore::new(Some(path), cx));
    let rt = h.rt.clone();
    let app = cx.new(|cx| AppStore::new(rt, spec, store, cx));
    let app = App { app, parent: "ws-repo".into(), _dir: dir };
    wait_until_app(cx, &app.app, |store, cx| {
        store.sessions().any(|slot| slot.session().is_some_and(|s| s.read(cx).workspace_store("ws-repo").is_some()))
    });
    app
}

impl App {
    /// The app's reply to a request, its I/O in real time and its timers on the test clock.
    fn ask(&self, cx: &mut TestAppContext, request: Value) -> Value {
        let app = self.app.clone();
        let (done, mut answer) = futures::channel::oneshot::channel();
        cx.update(|cx| {
            let task = control::answer(&app, &request.to_string(), cx);
            cx.spawn(async move |_| done.send(task.await).unwrap()).detach();
        });
        for _ in 0..3000 {
            cx.run_until_parked();
            if let Some(answer) = answer.try_recv().unwrap() {
                return answer;
            }
            std::thread::sleep(Duration::from_millis(10));
            cx.executor().advance_clock(Duration::from_millis(50));
        }
        panic!("no answer to {request}");
    }

    fn result(&self, cx: &mut TestAppContext, request: Value) -> Value {
        let mut answer = self.ask(cx, request.clone());
        assert!(answer.get("error").is_none(), "{request}: {answer}");
        answer["result"].take()
    }

    fn refused(&self, cx: &mut TestAppContext, request: Value) -> String {
        let answer = self.ask(cx, request);
        answer["error"]["code"].as_str().unwrap_or_else(|| panic!("{answer}")).to_owned()
    }
}

#[gpui_kit::test]
fn an_agent_is_forked_prompted_waited_for_and_read(cx: &mut TestAppContext) {
    isolated_home();
    cx.executor().allow_parking();
    let h = harness();
    let app = app(cx, &h);

    let listed = app.result(cx, json!({ "command": "list" }));
    assert_eq!(listed["workspaces"][0]["id"], "ws-repo");
    assert_eq!(listed["workspaces"][0]["branch"], "main");
    assert_eq!(listed["workspaces"][0]["agent"], Value::Null);

    // Forked, its agent started and prompted.
    let forked = app.result(
        cx,
        json!({ "command": "fork", "workspace": app.parent, "branch": { "named": "task" }, "prompt": { "text": "one" } }),
    );
    let child = forked["workspace"].as_str().unwrap().to_owned();
    let active = app.app.read_with(cx, |store, cx| {
        let session = store.sessions().find_map(|slot| slot.session()).unwrap().read(cx);
        session.active_workspace().map(str::to_owned)
    });
    assert_eq!(active.as_deref(), Some("ws-repo"), "the user stays where they are");
    assert!(h.daemon.root().join("repo/.worktrees/task").is_dir());
    let waited = app.result(cx, json!({ "command": "wait", "workspace": child, "timeout_secs": 30 }));
    assert_eq!(waited["agent"]["state"], "idle", "{waited}");
    let listed = app.result(cx, json!({ "command": "list" }));
    let row = listed["workspaces"].as_array().unwrap().iter().find(|row| row["id"] == child.as_str()).unwrap().clone();
    assert_eq!((&row["parent"], &row["branch"]), (&json!("ws-repo"), &json!("task")));

    // A prompt waited for is done when this returns, whatever the state before it was.
    let prompt = json!({ "command": "prompt", "workspace": child, "text": "two", "then": { "wait": { "timeout_secs": 30 } } });
    app.result(cx, prompt);
    let read = app.result(cx, json!({ "command": "read", "workspace": child, "lines": 2 }));
    assert_eq!(read["text"], "got <one>\ngot <two>");
    let read = app.result(cx, json!({ "command": "read", "workspace": child, "lines": 1 }));
    assert_eq!(read["text"], "got <two>");

    // An agent waiting for the user is not written to.
    let ask = json!({ "command": "prompt", "workspace": child, "text": "ask", "then": { "wait": { "timeout_secs": 30 } } });
    assert_eq!(app.result(cx, ask.clone())["agent"]["state"], "user_input_required");
    assert_eq!(app.refused(cx, ask), "agent_blocked");
    let read = app.result(cx, json!({ "command": "read", "workspace": child, "lines": 1 }));
    assert_eq!(read["text"], "got <ask>", "nothing was sent");
}

#[gpui_kit::test]
fn what_cannot_be_done_is_refused_with_a_code(cx: &mut TestAppContext) {
    isolated_home();
    cx.executor().allow_parking();
    let h = harness();
    let app = app(cx, &h);

    assert_eq!(app.refused(cx, json!({ "command": "dance" })), "invalid_request");
    let none = json!({ "command": "read", "workspace": "ws-none", "lines": 1 });
    assert_eq!(app.refused(cx, none), "workspace_not_found");
    for request in [
        json!({ "command": "read", "workspace": "ws-repo", "lines": 1 }),
        json!({ "command": "wait", "workspace": "ws-repo", "timeout_secs": 1 }),
        json!({ "command": "prompt", "workspace": "ws-repo", "text": "x", "then": "return" }),
    ] {
        assert_eq!(app.refused(cx, request), "no_agent");
    }
    // `main` is checked out already.
    let taken = json!({ "command": "fork", "workspace": "ws-repo", "branch": { "named": "main" }, "prompt": "none" });
    assert_eq!(app.refused(cx, taken), "fork_failed");
    // A fork without a prompt only makes the workspace.
    let forked = app.result(cx, json!({ "command": "fork", "workspace": "ws-repo", "branch": "random", "prompt": "none" }));
    assert!(forked["workspace"].is_string());
    let active = app.app.read_with(cx, |store, cx| {
        let session = store.sessions().find_map(|slot| slot.session()).unwrap().read(cx);
        session.active_workspace().map(str::to_owned)
    });
    assert_eq!(active.as_deref(), Some("ws-repo"));

    // Its shell is still starting the agent: a prompt now would be a command.
    let child = forked["workspace"].as_str().unwrap().to_owned();
    let prompt = json!({ "command": "prompt", "workspace": child, "text": "x", "then": "return" });
    let early = app.refused(cx, prompt.clone());
    assert!(["no_agent", "agent_not_ready"].contains(&early.as_str()), "{early}");
    for _ in 0..500 {
        let read = app.ask(cx, json!({ "command": "read", "workspace": child, "lines": 5 }));
        if read["result"]["text"].as_str().is_some_and(|text| text.contains("ready-42")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(app.result(cx, prompt), json!({ "sent": true }));
    // A wait runs out while the agent works.
    let wait = |secs: u64| json!({ "command": "wait", "workspace": child, "timeout_secs": secs });
    let outcome = app.ask(cx, wait(0));
    assert!(outcome["error"]["code"] == "timeout" || outcome["result"]["agent"].is_object(), "{outcome}");
    app.result(cx, wait(60));
}
