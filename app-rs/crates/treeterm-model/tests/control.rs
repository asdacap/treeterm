//! What an agent asks of an app: from `CallApp` at a real in-process daemon, as
//! `treeterm-daemon mcp` asks it, through the app's session and back.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};
use treeterm_core::local_daemon::LocalDaemonSpec;
use treeterm_core::settings::{self, Settings};
use treeterm_model::app_store::AppStore;
use treeterm_model::session_store::SessionStore;
use treeterm_model::settings_store::SettingsStore;
use treeterm_model::traffic::ConnectionTraffic;
use treeterm_proto::treeterm::WorkspaceRef;

mod common;
use common::{Harness, call, harness, wait_until_app};

/// Away from the real home, where the worktree registry is (see `app_store.rs`).
fn isolated_home() -> &'static Path {
    ISOLATED_HOME.get_or_init(|| {
        let home = tempfile::Builder::new()
            .prefix("tt-home")
            .tempdir_in("/tmp")
            .unwrap()
            .keep();
        // SAFETY: set once, before this test binary starts a daemon, a runtime or any other
        // thread that reads the environment.
        unsafe { std::env::set_var("HOME", &home) };
        // SAFETY: registers a plain `extern "C" fn` that captures nothing.
        let registered = unsafe { libc::atexit(remove_isolated_home) };
        assert_eq!(
            registered, 0,
            "atexit failed; {home:?} would be left behind"
        );
        home
    })
}

static ISOLATED_HOME: OnceLock<PathBuf> = OnceLock::new();

/// Runs at exit (libtest exits the process once the tests are done).
extern "C" fn remove_isolated_home() {
    let Some(home) = ISOLATED_HOME.get() else {
        return;
    };
    if let Err(error) = std::fs::remove_dir_all(home) {
        eprintln!("cannot remove the isolated HOME {home:?}: {error}");
    }
}

/// The agent: idle at `ready-42`, then for each line it reads working (its title spins) until
/// it says what it read. `ask` makes it wait for the user.
const AGENT: &str = r#"sh -c 'stty -echo; echo ready-$((40+2)); while read line; do printf "\033]0;spin\007"; sleep 1; echo "got <$line>"; printf "\033]0;\007"; done'"#;

/// An agent that shows what it was started with.
const ARGUMENTS: &str = r#"sh -c 'stty -echo; for arg; do echo "arg <$arg>"; done; echo "from <$TREETERM_WORKSPACE_ID>"; exec sleep 1000' agent"#;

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
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn app(cx: &mut TestAppContext, h: &Harness) -> App {
    let dir = tempfile::Builder::new()
        .prefix("tt")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir(dir.path().join("agent-detection")).unwrap();
    std::fs::write(dir.path().join("agent-detection/sh.toml"), RULES).unwrap();
    let instance = |id: &str, command: &str, agent: &str| {
        json!({
            "id": id, "name": id, "icon": "B", "command": command, "isDefault": false, "agent": agent,
            "enableSandbox": false, "allowNetwork": true, "backgroundColor": "#1a1a24",
            "disableScrollbar": false, "keepOnExit": true
        })
    };
    let instances = [
        // Prompted by typing: its rules know its screen.
        instance("bot", AGENT, "other"),
        // Started with its prompt.
        instance("claude", ARGUMENTS, "claude"),
        // Nothing is known of it.
        instance("mute", "sleep 1000", "other"),
    ];
    let mut chosen: Settings =
        settings::from_value(json!({ "aiHarness": { "instances": instances } })).unwrap();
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
    git(
        &repo,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let tab = |app: &str| {
        let state = json!({ "ptyId": null, "sandbox": { "enabled": false, "allowNetwork": true, "allowedPaths": [] } });
        json!({ "applicationId": app, "title": app, "state": state })
    };
    let tabs = json!({
        "t-shell": { "applicationId": "terminal", "title": "Terminal", "state": { "ptyId": null } },
        "t-claude": tab("aiharness-claude"),
        "t-bot": tab("aiharness-bot"),
        "t-mute": tab("aiharness-mute"),
        "t-gone": tab("aiharness-gone"),
    });
    let body = json!({
        "name": "repo", "status": "active", "isGitRepo": true, "isWorktree": false, "gitBranch": "main",
        "gitRootPath": repo, "appStates": tabs, "activeTabId": "t-shell", "metadata": {}, "createdAt": 1, "lastActivity": 1, "parentHash": ""
    });
    std::fs::write(
        h.daemon.workspaces_dir().join("ws-repo.json"),
        body.to_string(),
    )
    .unwrap();
    let refs = vec![WorkspaceRef {
        id: "ws-repo".into(),
        path: repo.to_string_lossy().into_owned(),
    }];
    futures::executor::block_on(h.conn.update_session(refs, None, "test-writer"))
        .unwrap()
        .unwrap();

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
    let app = App {
        app,
        parent: "ws-repo".into(),
        _dir: dir,
    };
    wait_until_app(cx, &app.app, |store, cx| {
        store.sessions().any(|slot| {
            slot.session()
                .is_some_and(|s| s.read(cx).workspace_store("ws-repo").is_some())
        })
    });
    app
}

impl App {
    /// The text a tool answers the agent in `tab` of the parent with, or its refusal's.
    fn tool(
        &self,
        cx: &mut TestAppContext,
        h: &Harness,
        tab: &str,
        name: &str,
        arguments: Value,
    ) -> Result<String, String> {
        let request = json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": name, "arguments": arguments },
        });
        let answer = call(cx, h, (&self.parent, tab), &request).unwrap();
        assert_eq!(answer["id"], 5, "{answer}");
        let text = answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .to_owned();
        if answer["result"]["isError"] == json!(true) {
            Err(text)
        } else {
            Ok(text)
        }
    }

    fn result(
        &self,
        cx: &mut TestAppContext,
        h: &Harness,
        tab: &str,
        name: &str,
        arguments: Value,
    ) -> Value {
        let text = self
            .tool(cx, h, tab, name, arguments.clone())
            .unwrap_or_else(|error| panic!("{name} {arguments}: {error}"));
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    /// The code of a refusal.
    fn refused(
        &self,
        cx: &mut TestAppContext,
        h: &Harness,
        tab: &str,
        name: &str,
        arguments: Value,
    ) -> String {
        let refusal = self.tool(cx, h, tab, name, arguments).expect_err(name);
        refusal.split(':').next().unwrap().to_owned()
    }

    fn active(&self, cx: &mut TestAppContext) -> Option<String> {
        self.app.read_with(cx, |store, cx| {
            let session = store
                .sessions()
                .find_map(|slot| slot.session())
                .unwrap()
                .read(cx);
            session.active_workspace().map(str::to_owned)
        })
    }

    /// `read` until `done`.
    fn screen(
        &self,
        cx: &mut TestAppContext,
        h: &Harness,
        workspace: &str,
        done: impl Fn(&str) -> bool,
    ) -> String {
        let mut last = Err("not read".to_owned());
        for _ in 0..500 {
            last = self.tool(
                cx,
                h,
                "t-shell",
                "read",
                json!({ "workspace": workspace, "lines": 40 }),
            );
            if let Ok(text) = &last
                && done(text)
            {
                return text.clone();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("{last:?}");
    }
}

#[gpui_kit::test]
fn a_fork_is_named_and_its_agent_begins_with_the_prompt(cx: &mut TestAppContext) {
    isolated_home();
    cx.executor().allow_parking();
    let h = harness();
    let app = app(cx, &h);

    let prompt = "Fix the login.\n\n- \"quoted\" $HOME `date`; done";
    let asked = json!({ "title": " Fix login ", "branch": "fix-login", "prompt": prompt });
    let forked = app.result(cx, &h, "t-claude", "fork", asked);
    let child = forked["workspace"].as_str().unwrap().to_owned();
    assert_eq!(forked["branch"], "fix-login");
    let path = h.daemon.root().join("repo/.worktrees/fix-login");
    assert!(path.is_dir());
    assert_eq!(
        forked["path"]
            .as_str()
            .map(|path| std::fs::canonicalize(path).unwrap()),
        path.canonicalize().ok()
    );
    assert_eq!(
        app.active(cx).as_deref(),
        Some("ws-repo"),
        "the user stays where they are"
    );

    let shown = app.screen(cx, &h, &child, |text| {
        text.contains(&format!("from <{child}>"))
    });
    let shown = shown.replace('\n', "");
    assert!(
        shown.contains(&format!("arg <{}>", prompt.replace('\n', ""))),
        "{shown}"
    );
    assert!(
        shown.contains("arg <--allowedTools=mcp__treeterm__fork>"),
        "{shown}"
    );
    // It can ask in turn, as itself.
    for expected in [
        "--mcp-config=",
        treeterm_testkit::TEST_PROGRAM,
        &format!(r#""TREETERM_WORKSPACE_ID":"{child}""#),
    ] {
        assert!(shown.contains(expected), "{expected}: {shown}");
    }

    let file = h.daemon.workspaces_dir().join(format!("{child}.json"));
    let file: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    assert_eq!(file["metadata"]["displayName"], "Fix login");
    assert_eq!(
        file["metadata"]["branchIsUserDefined"], "true",
        "the analyzer leaves it"
    );
    assert_eq!(file["parentId"], "ws-repo");
    let tabs: Vec<&Value> = file["appStates"].as_object().unwrap().values().collect();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0]["applicationId"], "aiharness-claude", "the caller's");
    assert!(
        !file.to_string().contains("Fix the login."),
        "a prompt is given once: {file}"
    );

    let listed = app.result(cx, &h, "t-claude", "list", json!({}));
    let row = listed["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == child.as_str())
        .unwrap()
        .clone();
    assert_eq!(
        (&row["name"], &row["parent"], &row["branch"]),
        (&json!("Fix login"), &json!("ws-repo"), &json!("fix-login"))
    );
    assert!(row["agent"]["tab"].is_string(), "{row}");

    // From a shell, the workspace's agent is the one to run.
    let other = json!({ "title": "Other", "branch": "other", "prompt": "-x" });
    let other = app.result(cx, &h, "t-shell", "fork", other)["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let shown = app.screen(cx, &h, &other, |text| text.contains("from <"));
    assert!(shown.contains("arg < -x>"), "not an option: {shown}");
}

#[gpui_kit::test]
fn an_agent_is_prompted_by_typing_waited_for_and_read(cx: &mut TestAppContext) {
    isolated_home();
    cx.executor().allow_parking();
    let h = harness();
    let app = app(cx, &h);

    let asked = json!({ "title": "Task", "branch": "task", "prompt": "one" });
    let forked = app.result(cx, &h, "t-bot", "fork", asked);
    let child = forked["workspace"].as_str().unwrap().to_owned();
    let wait = json!({ "workspace": child, "timeout_seconds": 60 });
    let waited = app.result(cx, &h, "t-bot", "wait", wait.clone());
    assert_eq!(waited["agent"]["state"], "idle", "{waited}");
    let read = |lines: usize| json!({ "workspace": child, "lines": lines });
    assert_eq!(app.result(cx, &h, "t-bot", "read", read(1)), "got <one>");

    // Seen working on it when this returns: a wait is for this prompt.
    let prompt = |text: &str| json!({ "workspace": child, "text": text });
    let sent = app.result(cx, &h, "t-bot", "prompt", prompt("two"));
    assert_eq!(sent["sent"], true);
    app.result(cx, &h, "t-bot", "wait", wait.clone());
    assert_eq!(
        app.result(cx, &h, "t-bot", "read", read(2)),
        "got <one>\ngot <two>"
    );

    // An agent waiting for the user is not written to.
    app.result(cx, &h, "t-bot", "prompt", prompt("ask"));
    assert_eq!(
        app.result(cx, &h, "t-bot", "wait", wait)["agent"]["state"],
        "user_input_required"
    );
    assert_eq!(
        app.refused(cx, &h, "t-bot", "prompt", prompt("ask")),
        "agent_blocked"
    );
    assert_eq!(
        app.result(cx, &h, "t-bot", "read", read(1)),
        "got <ask>",
        "nothing was sent"
    );
}

#[gpui_kit::test]
fn what_cannot_be_done_is_refused_with_a_code(cx: &mut TestAppContext) {
    isolated_home();
    cx.executor().allow_parking();
    let h = harness();
    let app = app(cx, &h);

    // Not a tool, or not MCP.
    let rpc = |cx: &mut TestAppContext, request: Value| {
        call(cx, &h, ("ws-repo", "t-bot"), &request).unwrap()
    };
    let answer = rpc(
        cx,
        json!({ "id": 1, "method": "tools/call", "params": { "name": "dance" } }),
    );
    assert_eq!(answer["error"]["code"], -32602);
    assert_eq!(
        rpc(cx, json!({ "id": 1, "method": "resources/list" }))["error"]["code"],
        -32601
    );
    assert_eq!(
        rpc(cx, json!({ "method": "ping" }))["error"]["code"],
        -32600
    );
    assert_eq!(
        rpc(cx, json!({ "id": "a", "method": "tools/list" }))["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    for (name, arguments) in [
        ("read", json!({ "workspace": "ws-none" })),
        ("wait", json!({ "workspace": "ws-none" })),
        ("prompt", json!({ "workspace": "ws-none", "text": "x" })),
    ] {
        assert_eq!(
            app.refused(cx, &h, "t-bot", name, arguments),
            "workspace_not_found"
        );
    }
    let fork = |title: &str, branch: &str, prompt: &str| json!({ "title": title, "branch": branch, "prompt": prompt });
    for (tab, asked, code) in [
        ("t-bot", fork(" ", "b", "p"), "invalid_name"),
        ("t-bot", fork("T", " ", "p"), "invalid_name"),
        ("t-bot", fork("T", "a/b", "p"), "invalid_name"),
        ("t-bot", fork("T", "b", " "), "invalid_prompt"),
        ("t-mute", fork("T", "b", "p"), "agent_unknown"),
        ("t-gone", fork("T", "b", "p"), "no_agent"),
        // `main` is checked out already.
        ("t-bot", fork("T", "main", "p"), "fork_failed"),
    ] {
        assert_eq!(
            app.refused(cx, &h, tab, "fork", asked.clone()),
            code,
            "{tab} {asked}"
        );
    }
    assert!(
        !h.daemon.root().join("repo/.worktrees/b").exists(),
        "nothing was created"
    );
    let stranger = json!({ "id": 5, "method": "tools/call", "params": { "name": "fork", "arguments": fork("T", "b", "p") } });
    let answer = call(cx, &h, ("ws-none", ""), &stranger).unwrap();
    assert!(
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("workspace_not_found"),
        "{answer}"
    );

    // Its shell is still starting the agent: a prompt now would be a command.
    let early = app.refused(
        cx,
        &h,
        "t-bot",
        "prompt",
        json!({ "workspace": "ws-repo", "text": "x" }),
    );
    assert!(
        [
            "no_agent",
            "agent_not_ready",
            "agent_blocked",
            "prompt_stalled"
        ]
        .contains(&early.as_str()),
        "{early}"
    );
}

fn session(cx: &mut TestAppContext, h: &Harness, workspace: &str) -> Entity<SessionStore> {
    let dir = h.daemon.root().join(workspace);
    std::fs::create_dir(&dir).unwrap();
    let body = json!({
        "name": workspace, "status": "active", "isGitRepo": false, "isWorktree": false, "appStates": {}, "metadata": {},
        "createdAt": 1, "lastActivity": 1, "parentHash": ""
    });
    std::fs::write(
        h.daemon.workspaces_dir().join(format!("{workspace}.json")),
        body.to_string(),
    )
    .unwrap();
    let refs = vec![WorkspaceRef {
        id: workspace.into(),
        path: dir.to_string_lossy().into_owned(),
    }];
    futures::executor::block_on(h.conn.update_session(refs, None, "test-writer"))
        .unwrap()
        .unwrap();
    let conn = h.conn.clone();
    let settings = cx.new(|_| SettingsStore::in_memory(Default::default()));
    let session = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client".into(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until_app(cx, &session, |session, _| {
        session.workspace_store(workspace).is_some()
    });
    session
}

#[gpui_kit::test]
fn a_host_is_served_its_own_session_until_that_goes(cx: &mut TestAppContext) {
    isolated_home();
    cx.executor().allow_parking();
    let (here, there) = (harness(), harness());
    let (_mine, theirs) = (
        session(cx, &here, "ws-mine"),
        session(cx, &there, "ws-theirs"),
    );
    let call_list = |cx: &mut TestAppContext, h: &Harness| {
        let request = json!({ "id": 1, "method": "tools/call", "params": { "name": "list" } });
        call(cx, h, ("", ""), &request).map(|answer| {
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
    };
    let listed = call_list(cx, &there).unwrap();
    assert!(
        listed.contains("ws-theirs") && !listed.contains("ws-mine"),
        "{listed}"
    );
    let request = json!({ "id": 1, "method": "tools/call", "params": { "name": "read", "arguments": { "workspace": "ws-mine" } } });
    let refused = call(cx, &there, ("ws-mine", ""), &request).unwrap();
    assert!(
        refused["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("workspace_not_found"),
        "{refused}"
    );

    theirs.update(cx, |session, cx| session.dispose(cx));
    let mut last = Ok(String::new());
    for _ in 0..500 {
        last = call_list(cx, &there);
        if last.is_err() {
            break;
        }
    }
    assert!(last.unwrap_err().contains("No TreeTerm app is connected"));
    call_list(cx, &here).unwrap();
}
