//! SessionStore against a real in-process daemon: membership, body sync, and tabs.

use std::collections::HashSet;

use gpui_kit::{AppContext as _, Entity, TestAppContext};
use treeterm_core::attention::{WorkspaceAttention, workspace_attention};
use treeterm_core::connection::WatchFailure;
use treeterm_core::daemon::DaemonConnection;
use treeterm_core::wire::workspace_file::{WorkspaceFile, WorkspaceStatus, WorktreeSettings};
use treeterm_model::review::{Processing, ReviewEvent};
use treeterm_model::session_store::{
    AdoptOptions, RemoveMode, SessionEvent, SessionState, SessionStore, WorkspaceEntry,
};
use treeterm_model::settings_store::SettingsStore;
use treeterm_model::traffic::{ConnectionTraffic, TrafficMeter};
use treeterm_model::tree_view_state::{ChildEdge, TreeViewState};
use treeterm_model::workspace_store::{MergeState, TabContent, Workspace, WorkspaceStore};
use treeterm_proto::treeterm::WorkspaceRef;

mod common;
use common::{Harness, Proxy, harness, recv, refusing_daemon, wait_until, wait_until_app};

/// A body for a workspace in a folder that is no repo, as [`publish`] places it: the git
/// info read on load finds it as recorded, so nothing is written.
fn body(name: &str, parent: Option<&str>) -> String {
    let mut json = serde_json::json!({
        "name": name, "status": "active", "isGitRepo": false, "isWorktree": parent.is_some(),
        "appStates": {}, "metadata": {}, "createdAt": 1, "lastActivity": 1, "parentHash": ""
    });
    if let Some(parent) = parent {
        json["parentId"] = parent.into();
    }
    json.to_string()
}

fn publish(h: &Harness, ids: &[&str]) {
    let path = h.daemon.root().to_string_lossy().into_owned();
    let refs = ids
        .iter()
        .map(|id| WorkspaceRef {
            id: (*id).into(),
            path: path.clone(),
        })
        .collect();
    futures::executor::block_on(h.conn.update_session(refs, None, "test-writer"))
        .unwrap()
        .unwrap();
}

/// [`publish`] in a directory that is gone: git cannot run there, so the git info read on
/// load keeps the git fields the bodies make up.
fn publish_gone(h: &Harness, ids: &[&str]) {
    let path = h.daemon.root().join("gone").to_string_lossy().into_owned();
    let refs = ids
        .iter()
        .map(|id| WorkspaceRef {
            id: (*id).into(),
            path: path.clone(),
        })
        .collect();
    futures::executor::block_on(h.conn.update_session(refs, None, "test-writer"))
        .unwrap()
        .unwrap();
}

fn open_store(cx: &mut TestAppContext, h: &Harness, client: &str) -> Entity<SessionStore> {
    let conn = h.conn.clone();
    let client = client.to_owned();
    let settings = cx.new(|_| SettingsStore::in_memory(Default::default()));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            client,
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    // Every workspace refreshes its git status on load: a child's PR lookup fails at once
    // instead of running the machine's `gh`.
    let github = std::sync::Arc::new(treeterm_core::github::UnavailableGitHub::new(
        "not in tests".to_owned(),
    ));
    store.update(cx, |s, _| s.set_github_api(github));
    store
}

fn loaded(s: &SessionStore, id: &str) -> bool {
    matches!(s.entry(id), Some(WorkspaceEntry::Loaded(_)))
}

/// `ids` are loaded and none of their git status refreshes (each runs one on load) is
/// running.
fn git_idle(s: &SessionStore, cx: &gpui_kit::App, ids: &[&str]) -> bool {
    ids.iter().all(|id| {
        loaded(s, id)
            && s.git_controller(id)
                .is_some_and(|c| !c.read(cx).is_refreshing())
    })
}

fn ws(s: &SessionStore, id: &str) -> Entity<WorkspaceStore> {
    s.workspace_store(id).expect("workspace loaded").clone()
}

fn file_on_disk(h: &Harness, id: &str) -> serde_json::Value {
    let bytes = std::fs::read(h.daemon.workspaces_dir().join(format!("{id}.json"))).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn tabs_on_disk(h: &Harness, id: &str) -> Vec<String> {
    file_on_disk(h, id)["appStates"]
        .as_object()
        .map(|tabs| tabs.keys().cloned().collect())
        .unwrap_or_default()
}

/// Wait for a file condition (the daemon writes from tokio threads).
fn wait_for_disk(cx: &mut TestAppContext, done: impl Fn() -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("disk condition not reached");
}

#[gpui_kit::test]
fn mirrors_refs_and_loads_workspace_bodies(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(
        h.daemon.workspaces_dir().join("root.json"),
        body("root", None),
    )
    .unwrap();
    std::fs::write(
        h.daemon.workspaces_dir().join("child.json"),
        body("child", Some("root")),
    )
    .unwrap();
    publish(&h, &["child", "root", "broken"]);

    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        matches!(s.state(), SessionState::Live)
            && loaded(s, "root")
            && loaded(s, "child")
            && matches!(s.entry("broken"), Some(WorkspaceEntry::Error { .. }))
    });

    cx.update(|cx| {
        let s = store.read(cx);
        let rows: Vec<(String, usize)> = s
            .tree_rows(&HashSet::new(), cx)
            .into_iter()
            .map(|r| (r.id, r.depth))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("root".into(), 0),
                ("child".into(), 1),
                ("broken".into(), 0)
            ]
        );
        match s.entry("broken") {
            Some(WorkspaceEntry::Error { error, .. }) => {
                assert!(error.contains("missing"), "{error}")
            }
            _ => unreachable!(),
        }
    });
}

#[gpui_kit::test]
fn the_debug_json_shows_each_entry_with_its_status(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(
        h.daemon.workspaces_dir().join("root.json"),
        body("root", None),
    )
    .unwrap();
    publish(&h, &["root", "broken"]);

    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        loaded(s, "root") && matches!(s.entry("broken"), Some(WorkspaceEntry::Error { .. }))
    });

    let json = cx.update(|cx| store.read(cx).debug_json(cx));
    assert!(
        json["sessionId"].as_str().is_some_and(|id| !id.is_empty()),
        "{json}"
    );
    assert_eq!(json["workspaces"]["root"]["status"], "loaded");
    assert_eq!(json["workspaces"]["root"]["data"]["id"], "root");
    assert_eq!(json["workspaces"]["root"]["data"]["name"], "root");
    assert_eq!(json["workspaces"]["broken"]["status"], "error");
    assert!(json["workspaces"]["broken"]["error"].is_string());

    // An operation on it failed: Electron's `operation-error` with its data, then the error.
    std::fs::write(h.daemon.workspaces_dir().join("root.json"), "{").unwrap();
    wait_until(cx, &store, |s| {
        matches!(s.entry("root"), Some(WorkspaceEntry::OperationError { .. }))
    });
    let json = cx.update(|cx| store.read(cx).debug_json(cx));
    let root = &json["workspaces"]["root"];
    let keys: Vec<&str> = root
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["status", "data", "error"]);
    assert_eq!(root["status"], "operation-error");
    assert_eq!(root["data"]["id"], "root");
    assert!(
        root["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("Invalid workspace file: ")),
        "{root}"
    );
}

/// `TabContentPortals` mounts the tabs of the active workspace while it is loaded, and also
/// while an operation's failure shows over them; not those of one that failed to load.
#[gpui_kit::test]
fn the_active_workspace_has_its_tabs_mounted_unless_it_failed_to_load(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(
        h.daemon.workspaces_dir().join("root.json"),
        body("root", None),
    )
    .unwrap();
    publish(&h, &["root", "broken"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        loaded(s, "root") && matches!(s.entry("broken"), Some(WorkspaceEntry::Error { .. }))
    });
    let mounted = |cx: &mut TestAppContext| {
        store.read_with(cx, |s, _| s.mounted_workspace().map(|w| w.entity_id()))
    };
    let root = store.read_with(cx, |s, _| ws(s, "root").entity_id());

    store.update(cx, |s, cx| s.set_active_workspace("root".into(), cx));
    assert_eq!(mounted(cx), Some(root));
    std::fs::write(h.daemon.workspaces_dir().join("root.json"), "{").unwrap();
    wait_until(cx, &store, |s| {
        matches!(s.entry("root"), Some(WorkspaceEntry::OperationError { .. }))
    });
    assert_eq!(mounted(cx), Some(root));

    store.update(cx, |s, cx| s.set_active_workspace("broken".into(), cx));
    assert_eq!(mounted(cx), None);
}

/// How many `Restored` the store emits.
fn record_restores(
    cx: &mut TestAppContext,
    store: &Entity<SessionStore>,
) -> std::rc::Rc<std::cell::Cell<usize>> {
    let restored = std::rc::Rc::new(std::cell::Cell::new(0));
    let sink = restored.clone();
    cx.update(|cx| {
        cx.subscribe(store, move |_, event: &SessionEvent, _| {
            if *event == SessionEvent::Restored {
                sink.set(sink.get() + 1);
            }
        })
        .detach()
    });
    restored
}

fn active(cx: &mut TestAppContext, store: &Entity<SessionStore>) -> Option<String> {
    store.read_with(cx, |s, _| s.active_workspace().map(str::to_owned))
}

#[gpui_kit::test]
fn a_restored_session_makes_its_first_workspace_active_and_says_so_once(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    std::fs::write(h.daemon.workspaces_dir().join("b.json"), body("b", None)).unwrap();
    publish(&h, &["b", "a"]);
    let store = open_store(cx, &h, "client-a");
    let restored = record_restores(cx, &store);

    // `handleRestore`: the first ref, by position, whether or not its body is in yet.
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));
    assert_eq!(active(cx, &store).as_deref(), Some("b"));
    assert_eq!(restored.get(), 1);
    wait_until(cx, &store, |s| loaded(s, "a") && loaded(s, "b"));
    assert_eq!(active(cx, &store).as_deref(), Some("b"));
    assert_eq!(
        cx.update(|cx| store.read(cx).debug_json(cx))["activeWorkspaceId"],
        "b"
    );

    // A later snapshot restores nothing.
    std::fs::write(h.daemon.workspaces_dir().join("c.json"), body("c", None)).unwrap();
    publish(&h, &["c", "b", "a"]);
    wait_until(cx, &store, |s| loaded(s, "c"));
    assert_eq!(active(cx, &store).as_deref(), Some("b"));
    assert_eq!(restored.get(), 1);
}

/// Every session event the store emits.
fn record_session_events(
    cx: &mut TestAppContext,
    store: &Entity<SessionStore>,
) -> std::rc::Rc<std::cell::RefCell<Vec<SessionEvent>>> {
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = events.clone();
    cx.update(|cx| {
        cx.subscribe(store, move |_, event: &SessionEvent, _| {
            sink.borrow_mut().push(event.clone())
        })
        .detach()
    });
    events
}

/// A store on `conn`, once its session watch failed, with the events it emitted.
fn failed_store(
    cx: &mut TestAppContext,
    conn: DaemonConnection,
) -> (Entity<SessionStore>, Vec<SessionEvent>) {
    let settings = cx.new(|_| SettingsStore::in_memory(Default::default()));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".to_owned(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    let events = record_session_events(cx, &store);
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Failed(_)));
    // The stream's end follows its error.
    std::thread::sleep(std::time::Duration::from_millis(100));
    cx.run_until_parked();
    let events = events.borrow().clone();
    (store, events)
}

#[gpui_kit::test]
fn a_session_that_does_not_load_is_reported_once_as_a_load_failure(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    // A daemon without SessionWatch is outdated.
    let (_old, conn) = refusing_daemon(tonic::Status::unimplemented("no SessionWatch"));
    let (store, events) = failed_store(cx, conn);
    assert_eq!(
        events,
        [SessionEvent::LoadFailed(WatchFailure::OutdatedDaemon(
            "12 UNIMPLEMENTED: no SessionWatch".to_owned()
        ))]
    );
    store.read_with(cx, |s, _| match s.state() {
        SessionState::Failed(reason) => assert_eq!(
            reason,
            "session watch failed: 12 UNIMPLEMENTED: no SessionWatch"
        ),
        _ => unreachable!(),
    });

    // Any other failure.
    let (_broken, conn) = refusing_daemon(tonic::Status::internal("boom"));
    let (_, events) = failed_store(cx, conn);
    assert_eq!(
        events,
        [SessionEvent::LoadFailed(WatchFailure::Other(
            "13 INTERNAL: boom".to_owned()
        ))]
    );
}

#[gpui_kit::test]
fn a_loaded_session_whose_watch_fails_reports_a_lost_connection(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let dir = tempfile::Builder::new()
        .prefix("tt")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = dir.path().join("p.sock");
    let proxy = Proxy::start(&socket, h.daemon.socket_path());
    let conn = futures::executor::block_on(DaemonConnection::open(&h.rt, &socket))
        .unwrap()
        .unwrap();
    let settings = cx.new(|_| SettingsStore::in_memory(Default::default()));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".to_owned(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    let events = record_session_events(cx, &store);
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));

    drop(proxy);
    let seen = events.clone();
    wait_until(cx, &store, move |_| {
        seen.borrow()
            .iter()
            .any(|event| matches!(event, SessionEvent::Failed(_)))
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    cx.run_until_parked();

    store.read_with(cx, |s, _| {
        assert!(matches!(s.state(), SessionState::Live), "its rows stay")
    });
    let events = events.borrow().clone();
    assert!(
        events
            .iter()
            .all(|event| matches!(event, SessionEvent::Restored | SessionEvent::Failed(_))),
        "no load failure: {events:?}"
    );
}

#[gpui_kit::test]
fn in_an_empty_session_the_first_workspace_to_load_becomes_active(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let store = open_store(cx, &h, "client-a");
    let restored = record_restores(cx, &store);
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));
    assert_eq!(restored.get(), 1);
    assert_eq!(active(cx, &store), None);

    // Another window adds one (`reconstructWorkspace`: `activeWorkspaceId ?? id`).
    std::fs::write(h.daemon.workspaces_dir().join("c.json"), body("c", None)).unwrap();
    publish(&h, &["c"]);
    wait_until(cx, &store, |s| loaded(s, "c"));
    assert_eq!(active(cx, &store).as_deref(), Some("c"));

    // The next one leaves it be.
    std::fs::write(h.daemon.workspaces_dir().join("d.json"), body("d", None)).unwrap();
    publish(&h, &["c", "d"]);
    wait_until(cx, &store, |s| loaded(s, "d"));
    assert_eq!(active(cx, &store).as_deref(), Some("c"));
}

#[gpui_kit::test]
fn an_opened_or_forked_workspace_is_active_from_its_placeholder_on(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));
    let path = repo.path.to_string_lossy().into_owned();
    let root = store.update(cx, |s, cx| {
        s.open_workspace(path, WorktreeSettings::default(), cx)
    });
    assert_eq!(
        active(cx, &store),
        Some(root.clone()),
        "active while its git info loads"
    );
    wait_until(cx, &store, |s| loaded(s, &root));
    assert_eq!(active(cx, &store), Some(root.clone()));

    // A quick fork's child is active as soon as its row appears (`createChildWithLoading`).
    let forked = store.update(cx, |s, cx| s.quick_fork(&root, cx));
    let child = recv(cx, forked).unwrap();
    assert_eq!(
        active(cx, &store),
        Some(child.clone()),
        "active from its placeholder on"
    );
    wait_child(cx, &store, &child);
    assert_eq!(file_of(cx, &store, &child).parent_id, Some(root.clone()));
    assert_eq!(active(cx, &store), Some(child.clone()));

    // Picking a workspace makes it active.
    store.update(cx, |s, cx| s.set_active_workspace(root.clone(), cx));
    assert_eq!(active(cx, &store), Some(root));
}

#[gpui_kit::test]
fn follows_ref_removal_and_body_changes(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let path = h.daemon.workspaces_dir().join("a.json");
    std::fs::write(&path, body("first", None)).unwrap();
    publish(&h, &["a", "b"]);

    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));

    std::fs::write(&path, body("second", None)).unwrap();
    wait_until_app(cx, &store, |s, cx| {
        ws(s, "a").read(cx).file().name == "second"
    });

    publish(&h, &["a"]);
    wait_until(cx, &store, |s| s.entry("b").is_none());
    wait_until_app(cx, &store, |s, cx| {
        s.tree_rows(&HashSet::new(), cx).len() == 1
    });
}

fn tick(cx: &mut TestAppContext) {
    cx.executor()
        .advance_clock(treeterm_core::traffic::TRAFFIC_TICK);
    cx.run_until_parked();
}

fn total(cx: &mut TestAppContext, meter: &Entity<TrafficMeter>) -> u64 {
    meter.read_with(cx, |m, _| m.rate().total_bytes)
}

#[gpui_kit::test]
fn a_workspaces_download_meter_outlives_its_session_store(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let traffic = cx.new(ConnectionTraffic::new);
    let settings = cx.new(|_| SettingsStore::in_memory(Default::default()));
    let open = |cx: &mut TestAppContext| {
        let (conn, settings, traffic) = (h.conn.clone(), settings.clone(), traffic.clone());
        let store =
            cx.new(|cx| SessionStore::new(conn, "client-a".into(), settings, None, traffic, cx));
        wait_until(cx, &store, |s| loaded(s, "a"));
        store
    };
    let first = open(cx);
    let meter = traffic.update(cx, |t, cx| t.workspace("a", cx));
    assert_eq!(
        first.read_with(cx, |s, cx| ws(s, "a").read(cx).traffic().clone()),
        meter
    );
    // What the workspace's terminals add to.
    meter.read_with(cx, |m, _| m.counter().add(100));
    tick(cx);

    // The connection's next generation (`handleReconnected`): a fresh store on the same meters.
    first.update(cx, |s, cx| s.dispose(cx));
    drop(first);
    let second = open(cx);
    tick(cx);

    assert_eq!(
        second.read_with(cx, |s, cx| ws(s, "a").read(cx).traffic().clone()),
        meter
    );
    assert_eq!(total(cx, &meter), 100);
}

#[gpui_kit::test]
fn a_removed_workspace_drops_its_download_meter_and_starts_from_0_if_it_comes_back(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a", "broken"]);
    let traffic = cx.new(ConnectionTraffic::new);
    let (conn, settings) = (
        h.conn.clone(),
        cx.new(|_| SettingsStore::in_memory(Default::default())),
    );
    let store = cx
        .new(|cx| SessionStore::new(conn, "client-a".into(), settings, None, traffic.clone(), cx));
    wait_until(cx, &store, |s| {
        loaded(s, "a") && matches!(s.entry("broken"), Some(WorkspaceEntry::Error { .. }))
    });
    let meter = store.read_with(cx, |s, cx| ws(s, "a").read(cx).traffic().clone());
    meter.read_with(cx, |m, _| m.counter().add(100));
    // An earlier generation of the connection loaded "broken".
    let broken = traffic.update(cx, |t, cx| t.workspace("broken", cx));

    // Another writer removes both (`onWorkspaceRemoved`; "broken" is a placeholder here).
    publish(&h, &[]);
    wait_until(cx, &store, |s| {
        s.entry("a").is_none() && s.entry("broken").is_none()
    });
    assert_ne!(
        traffic.update(cx, |t, cx| t.workspace("broken", cx)),
        broken
    );

    publish(&h, &["a"]);
    wait_until(cx, &store, |s| loaded(s, "a"));
    let back = store.read_with(cx, |s, cx| ws(s, "a").read(cx).traffic().clone());
    tick(cx);
    assert_ne!(back, meter);
    assert_eq!(total(cx, &back), 0);
}

#[gpui_kit::test]
fn adding_a_tab_creates_its_pty_and_persists_it(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));

    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("terminal", cx))
        .unwrap();
    // The PTY id lands in the tab's state, and from there on disk.
    wait_for_disk(cx, || {
        file_on_disk(&h, "a")["appStates"][&tab]["state"]["ptyId"].is_string()
    });
    let disk = file_on_disk(&h, "a");
    assert_eq!(disk["activeTabId"], tab.as_str());
    assert_eq!(disk["appStates"][&tab]["title"], "Terminal 1");
    // Our own write's echo is not re-applied: the terminal stays attached.
    wait_until_app(cx, &workspace, |w, _| {
        matches!(w.tab_content(&tab), Some(TabContent::Terminal(_)))
    });

    workspace.update(cx, |w, cx| w.remove_tab(&tab, cx));
    wait_for_disk(cx, || tabs_on_disk(&h, "a").is_empty());
    assert!(
        file_on_disk(&h, "a").get("activeTabId").is_none(),
        "no null for an absent optional"
    );
}

/// The PTYs of `count` tabs closed while they were being created: the daemon starts them
/// all the same, and each is killed once its id is known (`close()` chaining
/// `creating.then(kill)`). No GPUI work runs while they start, so no kill comes first.
fn closed_tabs_ptys_start_then_are_killed(cx: &mut TestAppContext, h: &Harness, count: usize) {
    for _ in 0..500 {
        if pty_ids(h).len() == count {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        pty_ids(h).len(),
        count,
        "the closed tabs' PTYs were created"
    );
    for _ in 0..500 {
        cx.run_until_parked();
        if pty_ids(h).is_empty() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("a closed tab's PTY was left running: {:?}", pty_ids(h));
}

#[gpui_kit::test]
fn closing_a_terminal_harness_or_runner_tab_while_its_pty_starts_kills_the_pty(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B", "command": "sleep 60",
            "isDefault": false, "enableSandbox": false, "allowNetwork": true,
            "backgroundColor": "#1a1a24", "disableScrollbar": false, "keepOnExit": false
        }]},
        "customRunner": { "instances": [{
            "id": "run", "name": "Run", "icon": "R", "commandTemplate": "sleep 60", "isDefault": false
        }]}
    }))
    .unwrap();
    let settings = cx.new(|_| SettingsStore::in_memory(settings));
    let conn = h.conn.clone();
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));

    // Each closed right after it opened, while its PTY is being created.
    workspace.update(cx, |w, cx| {
        for app in ["terminal", "aiharness-bot", "customrunner-run"] {
            let tab = w.add_tab(app, cx).unwrap();
            let starting = matches!(
                w.tab_content(&tab),
                Some(TabContent::StartingTerminal | TabContent::StartingHarness)
            );
            assert!(starting, "{app}");
            w.remove_tab(&tab, cx);
        }
    });
    closed_tabs_ptys_start_then_are_killed(cx, &h, 3);
}

#[gpui_kit::test]
fn a_tab_closed_while_its_pty_starts_has_it_killed_even_if_its_window_goes_first(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));

    cx.update(|cx| {
        workspace.update(cx, |w, cx| {
            let tab = w.add_tab("terminal", cx).unwrap();
            w.remove_tab(&tab, cx);
        });
        // The window closes, or its connection is replaced, before the PTY exists.
        store.update(cx, |s, cx| s.dispose(cx));
    });
    let gone = workspace.downgrade();
    drop((store, workspace));
    cx.update(|_| {}); // releases the dropped stores, and runs nothing else
    assert!(gone.upgrade().is_none(), "the workspace store is gone");
    closed_tabs_ptys_start_then_are_killed(cx, &h, 1);
}

#[gpui_kit::test]
fn removing_a_workspace_while_a_tabs_pty_starts_kills_the_pty(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));

    // What `remove_workspace` does to each workspace it removes: close every tab, then
    // drop the store (`on_workspace_removed`).
    workspace.update(cx, |w, cx| {
        let tab = w.add_tab("terminal", cx).unwrap();
        w.close_all_tabs(cx);
        // Until the store goes, the tab still says its terminal is starting.
        assert!(matches!(
            w.tab_content(&tab),
            Some(TabContent::StartingTerminal)
        ));
        w.dispose(cx);
    });
    closed_tabs_ptys_start_then_are_killed(cx, &h, 1);
}

/// A workspace whose removal fails after `close_all_tabs` (its git cleanup) keeps its
/// store and tabs. A tab whose PTY was starting takes that PTY once it exists, as Electron's
/// takes its id (`creating.then(updateTabState)`) before `close()` kills it, rather than
/// saying it is starting for good; the PTY is killed all the same.
#[gpui_kit::test]
fn a_tab_whose_pty_starts_while_its_workspace_removal_fails_attaches_to_it_and_kills_it(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    // Kept on exit: the tab stays once its program is gone, however the exit reads.
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B", "command": "sleep 60",
            "isDefault": false, "enableSandbox": false, "allowNetwork": true,
            "backgroundColor": "#1a1a24", "disableScrollbar": false, "keepOnExit": true
        }]}
    }))
    .unwrap();
    let settings = cx.new(|_| SettingsStore::in_memory(settings));
    let conn = h.conn.clone();
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));

    // `remove_workspace` closes every tab; the git cleanup then fails, so the store stays.
    let tab = workspace.update(cx, |w, cx| {
        let tab = w.add_tab("aiharness-bot", cx).unwrap();
        w.close_all_tabs(cx);
        assert!(matches!(
            w.tab_content(&tab),
            Some(TabContent::StartingHarness)
        ));
        tab
    });
    for _ in 0..500 {
        if pty_ids(&h).len() == 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let [pty] = <[String; 1]>::try_from(pty_ids(&h)).expect("the tab's PTY was created");
    closed_tabs_ptys_start_then_are_killed(cx, &h, 1);

    workspace.read_with(cx, |w, cx| {
        let Some(TabContent::Terminal(terminal)) = w.tab_content(&tab) else {
            panic!("the tab is attached, not starting");
        };
        assert_eq!(terminal.read(cx).pty_id(), pty);
        assert_eq!(
            w.workspace().file.app_states[&tab].state["ptyId"],
            pty.as_str()
        );
    });
}

/// …and one whose PTY fails to start says why, as an open tab does.
#[gpui_kit::test]
fn a_tab_whose_pty_fails_while_its_workspace_removal_fails_says_why(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let dir = tempfile::Builder::new()
        .prefix("tt")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = dir.path().join("p.sock");
    let proxy = Proxy::start(&socket, h.daemon.socket_path());
    let conn = futures::executor::block_on(DaemonConnection::open(&h.rt, &socket))
        .unwrap()
        .unwrap();
    let settings = cx.new(|_| SettingsStore::in_memory(Default::default()));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn.clone(),
            "client-a".into(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));

    // The daemon cannot be reached: the tab's PTY fails to start.
    drop(proxy);
    for _ in 0..500 {
        if futures::executor::block_on(conn.list_pty_sessions())
            .unwrap()
            .is_err()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let tab = workspace.update(cx, |w, cx| {
        let tab = w.add_tab("terminal", cx).unwrap();
        w.close_all_tabs(cx);
        tab
    });
    wait_until(cx, &workspace, |w| {
        !matches!(w.tab_content(&tab), Some(TabContent::StartingTerminal))
    });
    workspace.read_with(cx, |w, _| match w.tab_content(&tab) {
        Some(TabContent::Failed(error)) => {
            assert!(error.starts_with("Failed to start terminal: "), "{error}")
        }
        Some(_) | None => panic!("the tab says its PTY failed to start"),
    });
}

#[gpui_kit::test]
fn a_tab_unloaded_while_its_pty_starts_gets_that_pty_when_it_loads_again(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    // The tab's PTY already runs under its handle; the tab does not know its id yet.
    let create = treeterm_core::pty::CreatePty {
        cwd: h.daemon.root().to_string_lossy().into_owned(),
        handle: Some("tab-handle".to_owned()),
        ..treeterm_core::pty::CreatePty::default()
    };
    let pty = futures::executor::block_on(h.conn.create_pty(create))
        .unwrap()
        .unwrap();
    let mut file: serde_json::Value = serde_json::from_str(&body("a", None)).unwrap();
    file["appStates"]["t1"] = serde_json::json!({
        "applicationId": "terminal", "title": "Terminal 1",
        "state": { "ptyId": null, "ptyHandle": "tab-handle", "keepOnExit": false }
    });
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), file.to_string()).unwrap();
    publish(&h, &["a"]);

    // Unloaded (`dispose`: the window's connection replaced, say) as soon as it loads, with
    // the creation of its tab's PTY in flight. Unmount is not close.
    let unload = cx.update(|cx| cx.observe_new::<WorkspaceStore>(|w, _, cx| w.dispose(cx)));
    let first = open_store(cx, &h, "client-a");
    wait_until(cx, &first, |s| loaded(s, "a"));
    drop(unload);
    first.update(cx, |s, cx| s.dispose(cx));
    drop(first);

    // Loaded again, the tab gets the same PTY through its handle.
    let second = open_store(cx, &h, "client-b");
    let terminal =
        |s: &SessionStore, cx: &gpui_kit::App| match ws(s, "a").read(cx).tab_content("t1") {
            Some(TabContent::Terminal(terminal)) => Some(terminal.read(cx).pty_id().to_owned()),
            Some(_) | None => None,
        };
    wait_until_app(cx, &second, |s, cx| {
        loaded(s, "a") && terminal(s, cx).is_some()
    });
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    second.read_with(cx, |s, cx| {
        assert_eq!(terminal(s, cx).as_deref(), Some(pty.as_str()))
    });
    assert_eq!(pty_ids(&h), [pty], "nothing killed it");
}

#[gpui_kit::test]
fn a_review_tab_names_the_parent_of_any_child_workspace(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let write = |id: &str, body: String| {
        std::fs::write(h.daemon.workspaces_dir().join(format!("{id}.json")), body).unwrap()
    };
    // "worktree" is a worktree child of "root"; "plain" has "root" as its parent without
    // being a worktree.
    let mut plain: serde_json::Value = serde_json::from_str(&body("plain", Some("root"))).unwrap();
    plain["isWorktree"] = false.into();
    write("root", body("root", None));
    write("worktree", body("worktree", Some("root")));
    write("plain", plain.to_string());
    publish(&h, &["root", "worktree", "plain"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        ["root", "worktree", "plain"].iter().all(|id| loaded(s, id))
    });

    // The header's Review button (`openOrFocusTab('review', { parentWorkspaceId: parentId ?? undefined })`).
    let review_of = |cx: &mut TestAppContext, id: &str| {
        let workspace = store.read_with(cx, |s, _| ws(s, id));
        let tab = workspace
            .update(cx, |w, cx| w.open_or_focus_tab("review", cx))
            .unwrap();
        (
            tab.clone(),
            workspace.read_with(cx, |w, _| w.file().app_states[&tab].state.clone()),
        )
    };
    let (_, worktree) = review_of(cx, "worktree");
    assert_eq!(worktree["parentWorkspaceId"], "root");
    let (plain_tab, plain) = review_of(cx, "plain");
    assert_eq!(plain["parentWorkspaceId"], "root");
    let (root_tab, root) = review_of(cx, "root");
    assert!(root.get("parentWorkspaceId").is_none(), "{root}");

    // On disk for Electron: the parent's id, and no null for a top-level workspace.
    wait_for_disk(cx, || {
        file_on_disk(&h, "plain")["appStates"][&plain_tab]["state"]["parentWorkspaceId"] == "root"
    });
    wait_for_disk(cx, || {
        file_on_disk(&h, "root")["appStates"]
            .get(&root_tab)
            .is_some()
    });
    assert!(
        file_on_disk(&h, "root")["appStates"][&root_tab]["state"]
            .get("parentWorkspaceId")
            .is_none()
    );
}

#[gpui_kit::test]
fn a_tab_whose_program_exits_is_closed(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("terminal", cx))
        .unwrap();
    wait_until_app(cx, &workspace, |w, _| {
        matches!(w.tab_content(&tab), Some(TabContent::Terminal(_)))
    });
    let Some(TabContent::Terminal(terminal)) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        unreachable!()
    };
    // Live stream is enough: the PTY buffers input until the (user's own, possibly slow)
    // shell reads it.
    wait_until(cx, &terminal, |t| {
        *t.overlay() == treeterm_model::terminal::Overlay::Hidden
    });
    // Past the "exited immediately" window, so the exit closes the tab.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    terminal.update(cx, |t, cx| {
        t.set_focused(true, cx);
        t.write_input(b"exit 0\r", cx);
    });
    wait_for_disk(cx, || tabs_on_disk(&h, "a").is_empty());
}

#[gpui_kit::test]
fn concurrent_writers_both_keep_their_tabs(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    // Two windows on one session.
    let first = open_store(cx, &h, "client-a");
    let second = open_store(cx, &h, "client-b");
    wait_until(cx, &first, |s| loaded(s, "a"));
    wait_until(cx, &second, |s| loaded(s, "a"));

    let wa = first.read_with(cx, |s, _| ws(s, "a"));
    let wb = second.read_with(cx, |s, _| ws(s, "a"));
    // Metadata edits from both, in the same tick: one write loses the CAS race.
    wa.update(cx, |w, cx| w.update_metadata("fromA", "1", cx));
    wb.update(cx, |w, cx| w.update_metadata("fromB", "1", cx));
    wait_for_disk(cx, || {
        let disk = file_on_disk(&h, "a");
        disk["metadata"]["fromA"] == "1" || disk["metadata"]["fromB"] == "1"
    });
    // The loser adopts the winner once its watch reports it; its own edit was replaced, as
    // in Electron. (An edit made before that report would be replaced too.)
    for window in [&first, &second] {
        wait_until_app(cx, window, |s, cx| {
            let disk = file_on_disk(&h, "a")["metadata"].clone();
            serde_json::to_value(&ws(s, "a").read(cx).file().metadata).unwrap() == disk
        });
    }
    // A later edit from either side lands on top of the merged state.
    wb.update(cx, |w, cx| w.update_metadata("later", "1", cx));
    wait_for_disk(cx, || file_on_disk(&h, "a")["metadata"]["later"] == "1");
    wait_until_app(cx, &first, |s, cx| {
        ws(s, "a")
            .read(cx)
            .file()
            .metadata
            .get("later")
            .map(String::as_str)
            == Some("1")
    });
}

#[gpui_kit::test]
fn an_added_workspace_is_written_then_published(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let first = open_store(cx, &h, "client-a");
    let second = open_store(cx, &h, "client-b");
    wait_until(cx, &first, |s| matches!(s.state(), SessionState::Live));

    let path = h.daemon.root().to_string_lossy().into_owned();
    first.update(cx, |s, cx| {
        let workspace = Workspace {
            id: "ws-new".into(),
            path: path.clone(),
            file: WorkspaceFile {
                name: "new".into(),
                parent_id: None,
                status: WorkspaceStatus::Active,
                is_git_repo: false,
                git_branch: None,
                git_root_path: None,
                is_worktree: false,
                is_detached: Some(false),
                app_states: Default::default(),
                active_tab_id: None,
                metadata: [("sortOrder".to_owned(), "0".to_owned())].into(),
                settings: WorktreeSettings::default(),
                favourite_paths: Vec::new(),
                created_at: 1,
                last_activity: 1,
                extra: Default::default(),
            },
        };
        drop(s.add_workspace(workspace, cx));
    });
    // The other window learns of it through the session and loads its body.
    wait_until_app(cx, &second, |s, cx| {
        s.workspace_store("ws-new")
            .is_some_and(|w| w.read(cx).file().name == "new")
    });
    assert_eq!(file_on_disk(&h, "ws-new")["parentHash"], "");
    first.read_with(cx, |s, _| assert!(s.version() >= 2));
}

#[gpui_kit::test]
fn removing_a_workspace_takes_its_children_and_files_with_it(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(
        h.daemon.workspaces_dir().join("root.json"),
        body("root", None),
    )
    .unwrap();
    std::fs::write(
        h.daemon.workspaces_dir().join("child.json"),
        body("child", Some("root")),
    )
    .unwrap();
    std::fs::write(
        h.daemon.workspaces_dir().join("other.json"),
        body("other", None),
    )
    .unwrap();
    publish(&h, &["root", "child", "other"]);
    let store = open_store(cx, &h, "client-a");
    let watcher = open_store(cx, &h, "client-b");
    wait_until(cx, &store, |s| {
        loaded(s, "root") && loaded(s, "child") && loaded(s, "other")
    });
    wait_until(cx, &watcher, |s| loaded(s, "root"));
    assert_eq!(
        store
            .read_with(cx, |s, _| s.active_workspace().map(str::to_owned))
            .as_deref(),
        Some("root")
    );
    assert_eq!(
        watcher
            .read_with(cx, |s, _| s.active_workspace().map(str::to_owned))
            .as_deref(),
        Some("root")
    );

    store.update(cx, |s, cx| s.remove_workspace_keep_both("root", cx));
    wait_until(cx, &store, |s| {
        s.entry("root").is_none() && s.entry("child").is_none()
    });
    // Another window sees the membership change.
    wait_until(cx, &watcher, |s| {
        s.entry("root").is_none() && s.entry("child").is_none() && loaded(s, "other")
    });
    // The active workspace went: none is active (the pane reads "No workspace selected").
    assert_eq!(
        store.read_with(cx, |s, _| s.active_workspace().map(str::to_owned)),
        None
    );
    assert_eq!(
        watcher.read_with(cx, |s, _| s.active_workspace().map(str::to_owned)),
        None
    );
    wait_for_disk(cx, || {
        !h.daemon.workspaces_dir().join("root.json").exists()
            && !h.daemon.workspaces_dir().join("child.json").exists()
    });
    assert!(h.daemon.workspaces_dir().join("other.json").exists());
    // The lock was released.
    store.read_with(cx, |s, _| assert!(s.version() >= 3));
}

#[gpui_kit::test]
fn settings_changes_reach_live_terminals(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let settings = cx.new(|_| SettingsStore::in_memory(Default::default()));
    let conn = h.conn.clone();
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings.clone(),
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("terminal", cx))
        .unwrap();
    wait_until_app(cx, &workspace, |w, _| {
        matches!(w.tab_content(&tab), Some(TabContent::Terminal(_)))
    });

    settings.update(cx, |s, cx| {
        s.update(|settings| settings.terminal.font_size = 17.0, cx)
    });
    cx.run_until_parked();
    let Some(TabContent::Terminal(terminal)) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        unreachable!()
    };
    terminal.read_with(cx, |t, _| assert_eq!(t.options().settings.font_size, 17.0));
}

/// Wait until nobody writes `id`'s body any more (it stays the same for a while).
fn wait_for_quiet_disk(cx: &mut TestAppContext, h: &Harness, id: &str) {
    let (mut last, mut unchanged) = (file_on_disk(h, id), 0);
    for _ in 0..1000 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let now = file_on_disk(h, id);
        if now == last {
            unchanged += 1;
            if unchanged == 30 {
                return;
            }
        } else {
            (last, unchanged) = (now, 0);
        }
    }
    panic!("the body kept changing");
}

/// The terminal `tab` shows, once attached.
fn terminal_of(
    w: &WorkspaceStore,
    tab: &str,
) -> Option<Entity<treeterm_model::terminal::TerminalModel>> {
    match w.tab_content(tab) {
        Some(TabContent::Terminal(terminal)) => Some(terminal),
        _ => None,
    }
}

#[gpui_kit::test]
fn a_width_limit_flip_in_another_window_reaches_the_live_terminal(cx: &mut TestAppContext) {
    use treeterm_term::fit::WidthLimit;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let first = open_store(cx, &h, "client-a");
    let second = open_store(cx, &h, "client-b");
    wait_until(cx, &first, |s| loaded(s, "a"));
    wait_until(cx, &second, |s| loaded(s, "a"));
    let wa = first.read_with(cx, |s, _| ws(s, "a"));
    let wb = second.read_with(cx, |s, _| ws(s, "a"));
    let tab = wa.update(cx, |w, cx| w.add_tab("terminal", cx)).unwrap();
    wait_until(cx, &wa, |w| terminal_of(w, &tab).is_some());
    wait_until(cx, &wb, |w| terminal_of(w, &tab).is_some());
    // Both windows wrote the PTY id: let those writes land first, or the flip below could
    // lose the CAS race to one of them and be replaced.
    wait_for_quiet_disk(cx, &h, "a");
    let terminal = wa.read_with(cx, |w, _| terminal_of(w, &tab)).unwrap();
    let max_cols = terminal.read_with(cx, |t, _| t.options().settings.max_cols);
    assert_eq!(
        terminal.read_with(cx, |t, _| t.width_limit()),
        WidthLimit::Capped(max_cols)
    );

    // The other window turns the cap off: its own terminal at once, and this window's,
    // still attached, when the body arrives.
    wb.update(cx, |w, cx| w.set_width_limit_enabled(&tab, false, cx));
    let other = wb.read_with(cx, |w, _| terminal_of(w, &tab)).unwrap();
    assert_eq!(other.read_with(cx, |t, _| t.width_limit()), WidthLimit::Off);
    wait_until(cx, &terminal, |t| t.width_limit() == WidthLimit::Off);
    // And back on.
    wb.update(cx, |w, cx| w.set_width_limit_enabled(&tab, true, cx));
    wait_until(cx, &terminal, |t| {
        t.width_limit() == WidthLimit::Capped(max_cols)
    });
    wa.read_with(cx, |w, _| {
        assert_eq!(terminal_of(w, &tab), Some(terminal.clone()), "no re-attach")
    });
}

#[gpui_kit::test]
fn an_ai_harness_set_to_disable_scrollbar_draws_none(cx: &mut TestAppContext) {
    use treeterm_model::terminal::ScrollbarVisibility;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B", "command": "sleep 60",
            "isDefault": false, "enableSandbox": true, "allowNetwork": false,
            "backgroundColor": "#1a1a24", "disableScrollbar": true, "keepOnExit": true
        }]}
    }))
    .unwrap();
    let settings = cx.new(|_| SettingsStore::in_memory(settings));
    let conn = h.conn.clone();
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings.clone(),
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let bot = workspace
        .update(cx, |w, cx| w.add_tab("aiharness-bot", cx))
        .unwrap();
    let shell = workspace
        .update(cx, |w, cx| w.add_tab("terminal", cx))
        .unwrap();
    wait_until(cx, &workspace, |w| {
        terminal_of(w, &bot).is_some() && terminal_of(w, &shell).is_some()
    });
    let (bot_terminal, shell_terminal) = workspace.read_with(cx, |w, _| {
        (
            terminal_of(w, &bot).unwrap(),
            terminal_of(w, &shell).unwrap(),
        )
    });
    assert_eq!(
        bot_terminal.read_with(cx, |t, _| t.options().scrollbar),
        ScrollbarVisibility::Hidden
    );
    assert_eq!(
        shell_terminal.read_with(cx, |t, _| t.options().scrollbar),
        ScrollbarVisibility::Shown
    );

    // Turned off in the settings: the harness's live terminal draws it again.
    settings.update(cx, |s, cx| {
        s.update(
            |settings| settings.ai_harness.instances[0].disable_scrollbar = false,
            cx,
        )
    });
    wait_until(cx, &bot_terminal, |t| {
        t.options().scrollbar == ScrollbarVisibility::Shown
    });
}

#[gpui_kit::test]
fn the_debug_settings_reach_every_live_terminal(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "terminal": { "showRawChars": true },
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B", "command": "sleep 60",
            "isDefault": false, "enableSandbox": false, "allowNetwork": false,
            "backgroundColor": "#1a1a24", "disableScrollbar": false, "keepOnExit": true
        }]},
        "debug": { "showBadge": true }
    }))
    .unwrap();
    let settings = cx.new(|_| SettingsStore::in_memory(settings));
    let conn = h.conn.clone();
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings.clone(),
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let bot = workspace
        .update(cx, |w, cx| w.add_tab("aiharness-bot", cx))
        .unwrap();
    let shell = workspace
        .update(cx, |w, cx| w.add_tab("terminal", cx))
        .unwrap();
    wait_until(cx, &workspace, |w| {
        terminal_of(w, &bot).is_some() && terminal_of(w, &shell).is_some()
    });
    let terminals = workspace.read_with(cx, |w, _| {
        [
            terminal_of(w, &bot).unwrap(),
            terminal_of(w, &shell).unwrap(),
        ]
    });
    let debug = |t: &treeterm_model::terminal::TerminalModel| {
        (t.show_debug_badge(), t.options().settings.show_raw_chars)
    };
    for terminal in &terminals {
        assert_eq!(terminal.read_with(cx, |t, _| debug(t)), (true, true));
    }

    // Turned off in the settings: the live terminals follow.
    settings.update(cx, |s, cx| {
        s.update(
            |settings| {
                (settings.debug.show_badge, settings.terminal.show_raw_chars) = (false, false)
            },
            cx,
        )
    });
    for terminal in &terminals {
        wait_until(cx, terminal, |t| debug(t) == (false, false));
    }
}

/// Electron mounts only the shown workspace's terminals, and only a mounted terminal logs
/// Show Raw Characters' `[RAW]` lines.
#[gpui_kit::test]
fn only_the_shown_workspace_s_terminals_are_shown(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    for id in ["a", "b"] {
        std::fs::write(
            h.daemon.workspaces_dir().join(format!("{id}.json")),
            body(id, None),
        )
        .unwrap();
    }
    publish(&h, &["a", "b"]);
    let settings = treeterm_core::settings::from_value(
        serde_json::json!({ "terminal": { "showRawChars": true } }),
    );
    let settings = cx.new(|_| SettingsStore::in_memory(settings.unwrap()));
    let conn = h.conn.clone();
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a") && loaded(s, "b"));
    let [a, b] = ["a", "b"].map(|id| store.read_with(cx, |s, _| ws(s, id)));
    let add_terminal = |cx: &mut TestAppContext, workspace: &Entity<WorkspaceStore>| {
        let tab = workspace
            .update(cx, |w, cx| w.add_tab("terminal", cx))
            .unwrap();
        wait_until(cx, workspace, |w| terminal_of(w, &tab).is_some());
        workspace.read_with(cx, |w, _| terminal_of(w, &tab).unwrap())
    };
    let shown = |cx: &mut TestAppContext,
                 terminals: &[&Entity<treeterm_model::terminal::TerminalModel>]|
     -> Vec<bool> {
        terminals
            .iter()
            .map(|t| t.read_with(cx, |t, _| t.options().shown))
            .collect()
    };

    // The window does not show the session yet: a terminal added to its active workspace is
    // not shown.
    let in_a = add_terminal(cx, &a);
    assert_eq!(shown(cx, &[&in_a]), [false]);
    // The window shows the session: its active workspace's terminals are shown; a terminal
    // added to another workspace is not.
    store.update(cx, |s, cx| s.set_shown(true, cx));
    let in_b = add_terminal(cx, &b);
    assert_eq!(shown(cx, &[&in_a, &in_b]), [true, false]);
    // Another workspace is picked.
    store.update(cx, |s, cx| s.set_active_workspace("b".into(), cx));
    assert_eq!(shown(cx, &[&in_a, &in_b]), [false, true]);
    // A session pane (or another session) is shown instead.
    store.update(cx, |s, cx| s.set_shown(false, cx));
    assert_eq!(shown(cx, &[&in_a, &in_b]), [false, false]);
}

#[gpui_kit::test]
fn an_ai_harness_draws_on_its_css_background_whether_sandboxed_or_not(cx: &mut TestAppContext) {
    use treeterm_term::alacritty_terminal::vte::ansi::Rgb;
    use treeterm_term::palette::SANDBOX_BACKGROUND;
    cx.executor().allow_parking();
    let h = harness();
    // A Terminal tab opened sandboxed keeps Terminal's sandbox background.
    let mut file: serde_json::Value = serde_json::from_str(&body("a", None)).unwrap();
    file["appStates"]["boxed"] = serde_json::json!({
        "applicationId": "terminal", "title": "Terminal",
        "state": {
            "ptyId": null, "ptyHandle": "boxed-handle", "keepOnExit": false,
            "sandbox": { "enabled": true, "allowNetwork": false, "allowedPaths": [] }
        }
    });
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), file.to_string()).unwrap();
    publish(&h, &["a"]);
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B", "command": "sleep 60",
            "isDefault": false, "enableSandbox": true, "allowNetwork": false,
            "backgroundColor": "navy", "disableScrollbar": false, "keepOnExit": true
        }]}
    }))
    .unwrap();
    let settings = cx.new(|_| SettingsStore::in_memory(settings));
    let conn = h.conn.clone();
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings.clone(),
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let bot = workspace
        .update(cx, |w, cx| w.add_tab("aiharness-bot", cx))
        .unwrap();
    wait_until(cx, &workspace, |w| {
        terminal_of(w, &bot).is_some() && terminal_of(w, "boxed").is_some()
    });
    let (bot_terminal, boxed_terminal) = workspace.read_with(cx, |w, _| {
        (
            terminal_of(w, &bot).unwrap(),
            terminal_of(w, "boxed").unwrap(),
        )
    });
    let background = |terminal: &Entity<treeterm_model::terminal::TerminalModel>,
                      cx: &mut TestAppContext| {
        terminal.read_with(cx, |t, _| t.options().background)
    };
    assert_eq!(
        background(&bot_terminal, cx),
        Rgb {
            r: 0,
            g: 0,
            b: 0x80
        }
    );
    assert_eq!(background(&boxed_terminal, cx), SANDBOX_BACKGROUND);

    // Changed in the settings: the harness's live terminal takes it.
    let set_colour = |colour: &str, cx: &mut TestAppContext| {
        let colour = colour.to_owned();
        settings.update(cx, |s, cx| {
            s.update(
                |settings| settings.ai_harness.instances[0].background_color = colour,
                cx,
            )
        });
    };
    set_colour("rgb(10, 20, 30)", cx);
    wait_until(cx, &bot_terminal, |t| {
        t.options().background
            == Rgb {
                r: 10,
                g: 20,
                b: 30,
            }
    });
    // Not a colour: xterm.js's own black.
    set_colour("not a colour", cx);
    wait_until(cx, &bot_terminal, |t| {
        t.options().background == Rgb { r: 0, g: 0, b: 0 }
    });
    assert_eq!(background(&boxed_terminal, cx), SANDBOX_BACKGROUND);
}

#[gpui_kit::test]
fn an_ai_harness_tab_says_it_is_starting_and_that_a_state_without_a_sandbox_is_invalid(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    // A harness tab whose state has no `sandbox` (a corrupt file), not started yet.
    let mut file: serde_json::Value = serde_json::from_str(&body("a", None)).unwrap();
    file["appStates"]["broken"] = serde_json::json!({
        "applicationId": "aiharness-bot", "title": "Bot",
        "state": { "ptyId": null, "ptyHandle": "broken-handle", "keepOnExit": true }
    });
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), file.to_string()).unwrap();
    publish(&h, &["a"]);
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B", "command": "sleep 60",
            "isDefault": false, "enableSandbox": false, "allowNetwork": true,
            "backgroundColor": "#1a1a24", "disableScrollbar": false, "keepOnExit": true
        }]}
    }))
    .unwrap();
    let settings = cx.new(|_| SettingsStore::in_memory(settings));
    let conn = h.conn.clone();
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let invalid = |w: &WorkspaceStore| {
        matches!(
            w.tab_content("broken"),
            Some(TabContent::InvalidHarnessState)
        )
    };
    assert!(workspace.read_with(cx, |w, _| invalid(w)));

    // While their PTYs are being created: the harness says so, a terminal its own way.
    let (bot, shell, starting) = workspace.update(cx, |w, cx| {
        let bot = w.add_tab("aiharness-bot", cx).unwrap();
        let shell = w.add_tab("terminal", cx).unwrap();
        let starting = (w.tab_content(&bot), w.tab_content(&shell));
        (bot, shell, starting)
    });
    assert!(matches!(
        starting,
        (
            Some(TabContent::StartingHarness),
            Some(TabContent::StartingTerminal)
        )
    ));
    wait_until(cx, &workspace, |w| {
        terminal_of(w, &bot).is_some() && terminal_of(w, &shell).is_some()
    });

    // The invalid tab's terminal runs all the same; only the error shows.
    wait_until(cx, &workspace, |w| {
        w.file().app_states["broken"].state["ptyId"].is_string()
    });
    assert!(workspace.read_with(cx, |w, _| invalid(w)));
    // Once its state has a sandbox, the terminal it kept shows.
    let sandbox = serde_json::json!({ "enabled": false, "allowNetwork": true, "allowedPaths": [] });
    workspace.update(cx, |w, cx| {
        w.update_tab_state("broken", |state| state["sandbox"] = sandbox, cx)
    });
    assert!(workspace.read_with(cx, |w, _| terminal_of(w, "broken").is_some()));
}

#[gpui_kit::test]
fn opening_a_directory_adds_a_root_workspace_with_git_info_and_a_terminal(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = h.daemon.root().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);

    let first = open_store(cx, &h, "client-a");
    let second = open_store(cx, &h, "client-b");
    wait_until(cx, &first, |s| matches!(s.state(), SessionState::Live));
    let path = repo.to_string_lossy().into_owned();
    let id = first.update(cx, |s, cx| {
        s.open_workspace(path.clone(), WorktreeSettings::default(), cx)
    });
    assert!(first.read_with(cx, |s, _| matches!(
        s.entry(&id),
        Some(WorkspaceEntry::Loading { .. })
    )));

    wait_until_app(cx, &second, |s, cx| {
        s.workspace_store(&id)
            .is_some_and(|w| w.read(cx).file().name == "repo")
    });
    let disk = file_on_disk(&h, &id);
    assert_eq!(disk["isGitRepo"], true);
    assert_eq!(disk["gitBranch"], "main");
    assert_eq!(disk["metadata"]["sortOrder"], "0");
    // "Use Global Default": Electron's `defaultWorktreeSettings`.
    assert_eq!(
        disk["settings"],
        serde_json::json!({ "defaultApplicationId": "" })
    );
    let tab = disk["activeTabId"].as_str().unwrap().to_owned();
    assert_eq!(disk["appStates"][&tab]["applicationId"], "terminal");
    wait_for_disk(cx, || {
        file_on_disk(&h, &id)["appStates"][&tab]["state"]["ptyId"].is_string()
    });
}

#[gpui_kit::test]
fn a_child_workspace_is_a_new_worktree_from_the_parent_branch(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    // Worktrees go under the real ~/.treeterm/worktrees/<repo name>/: use a unique repo
    // name and remove what the test creates there.
    let repo_name = format!("tt-test-{}", uuid::Uuid::new_v4().simple());
    let repo = h.daemon.root().join(&repo_name);
    let worktrees_home = dirs::home_dir()
        .unwrap()
        .join(".treeterm/worktrees")
        .join(&repo_name);
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if self.0.exists() && std::fs::remove_dir_all(&self.0).is_err() {
                eprintln!("could not remove {}", self.0.display());
            }
        }
    }
    let _cleanup = Cleanup(worktrees_home.clone());
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);

    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));
    let path = repo.to_string_lossy().into_owned();
    let root = store.update(cx, |s, cx| {
        s.open_workspace(path, WorktreeSettings::default(), cx)
    });
    wait_until(cx, &store, |s| loaded(s, &root));
    let root_store = store.read_with(cx, |s, _| s.workspace_store(&root).unwrap().clone());
    root_store.update(cx, |w, cx| w.add_favourite_path("README.md", cx));

    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feature-x".into(), false, Some("try it".into()), cx)
        })
        .unwrap();
    wait_until(cx, &store, |s| {
        loaded(s, &child) || matches!(s.entry(&child), Some(WorkspaceEntry::Error { .. }))
    });
    if let Some(WorkspaceEntry::Error { error, .. }) =
        store.read_with(cx, |s, _| match s.entry(&child) {
            Some(WorkspaceEntry::Error { error, name }) => Some(WorkspaceEntry::Error {
                error: error.clone(),
                name: name.clone(),
            }),
            _ => None,
        })
    {
        panic!("child failed: {error}");
    }
    wait_for_disk(cx, || {
        h.daemon
            .workspaces_dir()
            .join(format!("{child}.json"))
            .exists()
    });
    let disk = file_on_disk(&h, &child);
    assert_eq!(disk["parentId"], root.as_str());
    assert_eq!(disk["isWorktree"], true);
    assert_eq!(disk["metadata"]["description"], "try it");
    // It lists no favourites of its own, and inherits the root's.
    assert_eq!(disk["favouritePaths"], serde_json::json!([]));
    let child_store = store.read_with(cx, |s, _| s.workspace_store(&child).unwrap().clone());
    assert_eq!(
        child_store.read_with(cx, |w, _| w.all_favourite_paths()),
        vec!["README.md".to_owned()]
    );
    let worktrees = git(&["worktree", "list"]);
    assert!(worktrees.lines().count() >= 2, "{worktrees}");
    assert!(worktrees_home.join("feature-x").exists());
    // The lock was released after publishing.
    wait_until(cx, &store, |s| s.version() >= 5);
    cx.update(|cx| {
        let rows: Vec<String> = store
            .read(cx)
            .tree_rows(&HashSet::new(), cx)
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(rows, vec![root.clone(), child.clone()]);
    });

    // Removing it deletes the worktree and its branch.
    store.update(cx, |s, cx| {
        s.remove_workspace(&child, RemoveMode::DeleteWorktreeAndBranch, cx)
    });
    wait_until(cx, &store, |s| s.entry(&child).is_none());
    wait_for_disk(cx, || !worktrees_home.join("feature-x").exists());
    assert!(!git(&["branch", "--list", "feature-x"]).contains("feature-x"));
    assert!(loaded_now(&store, cx, &root));
}

#[gpui_kit::test]
fn a_child_whose_worktree_git_has_forgotten_still_closes(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo_name = format!("tt-test-{}", uuid::Uuid::new_v4().simple());
    let repo = h.daemon.root().join(&repo_name);
    let worktrees_home = dirs::home_dir()
        .unwrap()
        .join(".treeterm/worktrees")
        .join(&repo_name);
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if self.0.exists() && std::fs::remove_dir_all(&self.0).is_err() {
                eprintln!("could not remove {}", self.0.display());
            }
        }
    }
    let _cleanup = Cleanup(worktrees_home.clone());
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ]);

    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));
    let path = repo.to_string_lossy().into_owned();
    let root = store.update(cx, |s, cx| {
        s.open_workspace(path, WorktreeSettings::default(), cx)
    });
    wait_until(cx, &store, |s| loaded(s, &root));
    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "gone".into(), false, None, cx)
        })
        .unwrap();
    wait_until(cx, &store, |s| loaded(s, &child));
    let child_dir = worktrees_home.join("gone");
    wait_for_disk(cx, || child_dir.exists());
    // Wait for the lock to be released after publishing, so removal is not refused.
    wait_until(cx, &store, |s| s.version() >= 5);

    // The checkout is deleted by hand and git forgets it: `git worktree remove` now fails
    // with "is not a working tree".
    std::fs::remove_dir_all(&child_dir).unwrap();
    git(&["worktree", "prune"]);
    assert_eq!(
        git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );

    store.update(cx, |s, cx| {
        s.remove_workspace(&child, RemoveMode::DeleteWorktreeAndBranch, cx)
    });
    wait_until(cx, &store, |s| s.entry(&child).is_none());
    assert!(loaded_now(&store, cx, &root));
}

fn loaded_now(store: &Entity<SessionStore>, cx: &mut TestAppContext, id: &str) -> bool {
    store.read_with(cx, |s, _| loaded(s, id))
}

#[gpui_kit::test]
fn merging_a_child_brings_its_commits_into_the_parent_and_removes_it(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AfterMerge;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo_name = format!("tt-test-{}", uuid::Uuid::new_v4().simple());
    let repo = h.daemon.root().join(&repo_name);
    let worktrees_home = dirs::home_dir()
        .unwrap()
        .join(".treeterm/worktrees")
        .join(&repo_name);
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if self.0.exists() && std::fs::remove_dir_all(&self.0).is_err() {
                eprintln!("could not remove {}", self.0.display());
            }
        }
    }
    let _cleanup = Cleanup(worktrees_home.clone());
    std::fs::create_dir_all(&repo).unwrap();
    let git_in = |dir: &std::path::Path, args: &[&str]| {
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
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git_in(&repo, &["init", "-q", "-b", "main"]);
    git_in(
        &repo,
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );

    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));
    let path = repo.to_string_lossy().into_owned();
    let root = store.update(cx, |s, cx| {
        s.open_workspace(path, WorktreeSettings::default(), cx)
    });
    wait_until(cx, &store, |s| loaded(s, &root));
    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feat-merge".into(), false, None, cx)
        })
        .unwrap();
    wait_until(cx, &store, |s| loaded(s, &child));
    let child_dir = worktrees_home.join("feat-merge");
    wait_for_disk(cx, || child_dir.exists());

    // Uncommitted work in the child is auto-committed before a merge that removes it.
    std::fs::write(child_dir.join("feature.txt"), "done\n").unwrap();
    std::process::Command::new("git")
        .args(["config", "user.email", "t@t"])
        .current_dir(&repo)
        .status()
        .unwrap();
    std::process::Command::new("git")
        .args(["config", "user.name", "t"])
        .current_dir(&repo)
        .status()
        .unwrap();
    // From the child's Review tab, which names its parent for Electron (`parentWorkspaceId`).
    let child_ws = store.read_with(cx, |s, _| ws(s, &child));
    let child_path = child_ws.read_with(cx, |w, _| w.workspace().path.clone());
    let tab = child_ws
        .update(cx, |w, cx| w.add_tab("review", cx))
        .unwrap();
    assert_eq!(
        child_ws.read_with(cx, |w, _| {
            w.file().app_states[&tab].state["parentWorkspaceId"].clone()
        }),
        serde_json::json!(root)
    );
    let Some(TabContent::Review(review)) = child_ws.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a review tab");
    };
    // As a user would: once the tab has loaded. Its git reads in the worktree would race
    // the auto-commit for the index lock.
    wait_until(cx, &review, |r| {
        !r.is_loading() && r.overview().uncommitted == 1
    });
    let (events, _events) = record_events(cx, &review);
    review.update(cx, |r, cx| r.merge(false, AfterMerge::Remove, cx));
    // After the conflict check, the uncommitted file is confirmed first.
    wait_until(cx, &review, |_| {
        events.borrow().contains(&ReviewEvent::ConfirmMerge {
            squash: false,
            files: 1,
        })
    });
    assert!(
        child_ws.read_with(cx, |w, _| w.merge_output().is_none()),
        "nothing merges before the answer"
    );
    review.update(cx, |r, cx| r.confirm_merge(false, cx));
    wait_until(cx, &store, |s| {
        s.entry(&child).is_none()
            || matches!(s.entry(&child), Some(WorkspaceEntry::OperationError { .. }))
    });
    if let Some(error) = store.read_with(cx, |s, _| match s.entry(&child) {
        Some(WorkspaceEntry::OperationError { error, .. }) => Some(error.clone()),
        _ => None,
    }) {
        panic!("merge failed: {error}");
    }
    assert_eq!(
        std::fs::read_to_string(repo.join("feature.txt")).unwrap(),
        "done\n"
    );
    assert!(
        git_in(&repo, &["log", "--oneline"])
            .contains("WIP: Auto-commit before merge from feat-merge")
    );
    wait_for_disk(cx, || !child_dir.exists());
    assert!(!git_in(&repo, &["branch", "--list", "feat-merge"]).contains("feat-merge"));
    // git's output went to the merged workspace (its Review tab), and went with it.
    wait_until(cx, &child_ws, |w| {
        w.merge_output()
            .is_some_and(|o| o.state == MergeState::Succeeded)
    });
    let output = child_ws
        .read_with(cx, |w, _| w.merge_output().cloned())
        .unwrap();
    assert_eq!(output.title(), "Merge feat-merge and remove worktree");
    // The merge, then the cleanup's commands and git's replies, as they ran.
    let at = |line: &str| {
        output
            .output
            .find(line)
            .unwrap_or_else(|| panic!("no {line:?} in {}", output.output))
    };
    let steps = [
        "$ git merge feat-merge\n".to_owned(),
        "$ git rev-parse --abbrev-ref HEAD\nfeat-merge\n".to_owned(),
        format!("$ git worktree remove {child_path} --force\n"),
        "$ git branch -D feat-merge\nDeleted branch feat-merge".to_owned(),
    ];
    let positions: Vec<usize> = steps.iter().map(|step| at(step)).collect();
    assert!(positions.is_sorted(), "{}", output.output);
    let root_ws = store.read_with(cx, |s, _| ws(s, &root));
    assert!(
        root_ws.read_with(cx, |w, _| w.merge_output().is_none()),
        "the parent shows no merge output"
    );
}

#[gpui_kit::test]
fn a_failed_merge_shows_on_the_merged_workspace_only(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AfterMerge;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feat-fail".into(), false, None, cx)
        })
        .unwrap();
    wait_child(cx, &store, &child);
    // The parent's uncommitted work refuses the merge.
    std::fs::write(repo.path.join("dirty.txt"), "x\n").unwrap();
    let child_ws = store.read_with(cx, |s, _| ws(s, &child));
    let tab = child_ws
        .update(cx, |w, cx| w.add_tab("review", cx))
        .unwrap();
    let Some(TabContent::Review(review)) = child_ws.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a review tab");
    };
    review.update(cx, |r, cx| r.merge(true, AfterMerge::Keep, cx));
    // The conflict check comes first (an untracked file in the parent is no conflict).
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::CheckingConflicts
    );
    wait_until(cx, &child_ws, |w| {
        w.merge_output()
            .is_some_and(|o| o.state == MergeState::Failed)
    });
    let output = review.read_with(cx, |r, cx| r.merge_output(cx)).unwrap();
    assert_eq!(output.title(), "Squash merge feat-fail");
    assert!(
        output.output.ends_with("\nMerge failed: Parent workspace has uncommitted changes. Commit or stash them before merging.\n"),
        "{}",
        output.output
    );
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::Idle
    );
    assert!(store.read_with(cx, |s, _| matches!(
        s.entry(&child),
        Some(WorkspaceEntry::OperationError { .. })
    )));
    let root_ws = store.read_with(cx, |s, _| ws(s, &root));
    assert!(
        root_ws.read_with(cx, |w, _| w.merge_output().is_none()),
        "the parent shows no merge output"
    );

    // A running merge's output cannot be hidden (the session's merge is running at once).
    store.update(cx, |s, cx| {
        s.merge_workspace(&child, true, AfterMerge::Keep, cx)
    });
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::Merging
    );
    review.update(cx, |r, cx| r.dismiss_merge_output(cx));
    assert!(review.read_with(cx, |r, cx| r.merge_output(cx).is_some()));
    wait_until(cx, &child_ws, |w| {
        w.merge_output()
            .is_some_and(|o| o.state == MergeState::Failed)
    });
    review.update(cx, |r, cx| r.dismiss_merge_output(cx));
    assert!(child_ws.read_with(cx, |w, _| w.merge_output().is_none()));
}

#[gpui_kit::test]
fn merge_and_keep_reloads_the_review(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AfterMerge;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feat-keep".into(), false, None, cx)
        })
        .unwrap();
    wait_child(cx, &store, &child);
    let child_ws = store.read_with(cx, |s, _| ws(s, &child));
    let child_dir =
        std::path::PathBuf::from(child_ws.read_with(cx, |w, _| w.workspace().path.clone()));
    std::fs::write(child_dir.join("kept.txt"), "kept\n").unwrap();
    for args in [
        &["add", "kept.txt"][..],
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            "kept",
        ],
    ] {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&child_dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let tab = child_ws
        .update(cx, |w, cx| w.add_tab("review", cx))
        .unwrap();
    let Some(TabContent::Review(review)) = child_ws.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a review tab");
    };
    wait_until(cx, &review, |r| r.overview().committed == 1);

    review.update(cx, |r, cx| r.merge(false, AfterMerge::Keep, cx));
    // A clean conflict check first, then the merge itself.
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::CheckingConflicts
    );
    wait_until(cx, &child_ws, |w| {
        w.merge_output()
            .is_some_and(|o| o.state != MergeState::Running)
    });
    let output = child_ws
        .read_with(cx, |w, _| w.merge_output().cloned())
        .unwrap();
    assert_eq!(output.state, MergeState::Succeeded, "{}", output.output);
    assert_eq!(output.title(), "Merge feat-keep");
    assert_eq!(
        std::fs::read_to_string(repo.path.join("kept.txt")).unwrap(),
        "kept\n"
    );
    // The branch is in its base now: nothing left to review.
    wait_until(cx, &review, |r| r.overview().committed == 0);
    assert!(
        store.read_with(cx, |s, _| loaded(s, &child)),
        "the workspace is kept"
    );
}

fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Write `text` to `file` in `dir` and commit it.
fn commit_file(dir: &std::path::Path, file: &str, text: &str) {
    std::fs::write(dir.join(file), text).unwrap();
    git_in(dir, &["add", file]);
    git_in(dir, &["commit", "-q", "-m", file]);
}

/// A child of `repo`'s workspace whose branch changed `a.txt`'s line, with a Review tab open
/// on it: `(child, its review)`. The parent is still at the line's first version.
fn child_with_review(
    cx: &mut TestAppContext,
    store: &Entity<SessionStore>,
    repo: &TempRepo,
    name: &str,
) -> (
    Entity<WorkspaceStore>,
    Entity<treeterm_model::review::ReviewModel>,
) {
    commit_file(&repo.path, "a.txt", "base\n");
    let root = open_repo_workspace(cx, store, repo);
    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, name.into(), false, None, cx)
        })
        .unwrap();
    wait_child(cx, store, &child);
    let child_ws = store.read_with(cx, |s, _| ws(s, &child));
    let child_dir =
        std::path::PathBuf::from(child_ws.read_with(cx, |w, _| w.workspace().path.clone()));
    commit_file(&child_dir, "a.txt", "child\n");
    let review = review_tab(cx, &child_ws, serde_json::json!({}));
    (child_ws, review)
}

/// "Refresh changes", until its conflict check is over: every conflict state shown meanwhile.
fn recheck(
    cx: &mut TestAppContext,
    review: &Entity<treeterm_model::review::ReviewModel>,
) -> Vec<treeterm_model::review::Conflicts> {
    use treeterm_model::review::{ConflictCheck, Conflicts};
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Conflicts>::new()));
    let record = seen.clone();
    let _observe = cx.update(|cx| {
        cx.observe(review, move |review, cx| {
            record
                .borrow_mut()
                .push(review.read(cx).conflicts().clone())
        })
    });
    review.update(cx, |r, cx| r.refresh(cx));
    wait_until(cx, review, |_| {
        let seen = seen.borrow();
        let checking = seen.iter().position(|c| c.check == ConflictCheck::Checking);
        checking.is_some_and(|at| {
            seen[at..]
                .iter()
                .any(|c| c.check != ConflictCheck::Checking)
        })
    });
    seen.take()
}

#[gpui_kit::test]
fn the_last_conflicts_stay_while_rechecking(cx: &mut TestAppContext) {
    use treeterm_model::review::ConflictCheck;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let (_, review) = child_with_review(cx, &store, &repo, "feat-stale");
    commit_file(&repo.path, "a.txt", "root\n");
    recheck(cx, &review);
    let conflicts = review.read_with(cx, |r, _| r.conflicts().clone());
    assert_eq!(conflicts.check, ConflictCheck::Idle);
    assert_eq!(conflicts.last.conflicted_files, vec!["a.txt".to_owned()]);
    assert!(conflicts.parent_has_new_commits);

    // Every state shown during a re-check still has the conflicts and the parent's commits
    // (the banner, "(has conflicts)" and the prompt buttons stay).
    for state in recheck(cx, &review) {
        assert!(
            state.has_conflicts() && state.parent_has_new_commits,
            "{state:?}"
        );
    }
}

#[gpui_kit::test]
fn a_merge_that_now_conflicts_is_refused_before_git_merge(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AfterMerge;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let (child_ws, review) = child_with_review(cx, &store, &repo, "feat-now");
    recheck(cx, &review);
    assert!(
        !review.read_with(cx, |r, _| r.conflicts().has_conflicts()),
        "no conflicts yet"
    );
    // The parent moves on with a conflicting edit; the tab has not checked since.
    commit_file(&repo.path, "a.txt", "root\n");

    let (events, _events) = record_events(cx, &review);
    for (squash, after) in [(false, AfterMerge::Remove), (true, AfterMerge::Keep)] {
        review.update(cx, |r, cx| r.merge(squash, after, cx));
        // The fresh check runs first; a second click meanwhile does nothing.
        assert_eq!(
            review.read_with(cx, |r, cx| r.processing(cx)),
            Processing::CheckingConflicts
        );
        review.update(cx, |r, cx| r.merge(squash, after, cx));
        wait_until_app(cx, &review, |r, cx| r.processing(cx) == Processing::Idle);
    }
    let refused = "Cannot merge: 1 conflict(s) detected. Resolve conflicts first.".to_owned();
    assert_eq!(alerts(&events), vec![refused.clone(), refused]);
    assert!(
        !events.borrow().iter().any(|e| matches!(
            e,
            ReviewEvent::MergeRequested { .. } | ReviewEvent::ConfirmMerge { .. }
        )),
        "{:?}",
        events.borrow()
    );
    // The banner and "(has conflicts)" show them; what the parent has is the next check's.
    let conflicts = review.read_with(cx, |r, _| r.conflicts().clone());
    assert_eq!(conflicts.last.conflicted_files, vec!["a.txt".to_owned()]);
    assert!(!conflicts.parent_has_new_commits);
    // git never ran the merge: the parent is clean, not stopped half-way.
    assert!(!repo.path.join(".git/MERGE_HEAD").exists());
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    assert!(child_ws.read_with(cx, |w, _| w.merge_output().is_none()));
}

#[gpui_kit::test]
fn a_merge_whose_conflict_check_cannot_run_still_merges(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AfterMerge;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feat-gone".into(), false, None, cx)
        })
        .unwrap();
    wait_child(cx, &store, &child);
    // Its git status refresh on load re-reads the branch git has: let it finish first.
    wait_until_app(cx, &store, |s, cx| git_idle(s, cx, &[&child]));
    // The child records a branch git does not have: the dry-run fails on it.
    let child_ws = store.read_with(cx, |s, _| ws(s, &child));
    child_ws.update(cx, |w, cx| w.set_git_branch("no-such-branch", cx));
    let review = review_tab(cx, &child_ws, serde_json::json!({}));
    let (events, _events) = record_events(cx, &review);

    review.update(cx, |r, cx| r.merge(false, AfterMerge::Keep, cx));
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::CheckingConflicts
    );
    // As Electron, the merge goes ahead, and git's own refusal is the outcome.
    wait_until(cx, &child_ws, |w| {
        w.merge_output()
            .is_some_and(|o| o.state == MergeState::Failed)
    });
    assert!(events.borrow().contains(&ReviewEvent::MergeRequested {
        squash: false,
        after: AfterMerge::Keep
    }));
    assert!(alerts(&events).is_empty());
    let output = child_ws
        .read_with(cx, |w, _| w.merge_output().cloned())
        .unwrap();
    let last = output
        .output
        .trim_end()
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .to_owned();
    assert!(
        last.starts_with("Merge failed: ") && !last.starts_with("Merge failed: Merge failed:"),
        "{}",
        output.output
    );
}

#[gpui_kit::test]
fn a_merge_skips_the_conflict_check_while_the_parent_is_unknown(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AfterMerge;
    cx.executor().allow_parking();
    let h = harness();
    let orphan = serde_json::json!({
        "name": "orphan", "status": "active", "isGitRepo": true, "isWorktree": true, "gitBranch": "feat",
        "parentId": "missing", "appStates": {}, "metadata": {}, "createdAt": 1, "lastActivity": 1, "parentHash": ""
    });
    std::fs::write(
        h.daemon.workspaces_dir().join("orphan.json"),
        orphan.to_string(),
    )
    .unwrap();
    publish(&h, &["orphan"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "orphan"));
    let workspace = store.read_with(cx, |s, _| ws(s, "orphan"));
    let review = review_tab(cx, &workspace, serde_json::json!({}));
    let header = review.read_with(cx, |r, cx| r.header(cx));
    assert!(
        header.has_parent && header.parent_branch.is_none() && !header.detached,
        "{header:?}"
    );
    let (events, _events) = record_events(cx, &review);

    // No branch to check against: the merge is asked for at once, and the session refuses it.
    review.update(cx, |r, cx| r.merge(false, AfterMerge::Keep, cx));
    assert!(events.borrow().contains(&ReviewEvent::MergeRequested {
        squash: false,
        after: AfterMerge::Keep
    }));
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::Merging
    );
    wait_until(cx, &workspace, |w| {
        w.merge_output()
            .is_some_and(|o| o.state == MergeState::Failed)
    });
    let output = workspace
        .read_with(cx, |w, _| w.merge_output().cloned())
        .unwrap();
    assert!(
        output
            .output
            .ends_with("\nMerge failed: Parent workspace not found or not a git repo\n"),
        "{}",
        output.output
    );
    assert!(
        store.read_with(cx, |s, _| loaded(s, "orphan")),
        "a refusal shows no error on the workspace"
    );
}

#[gpui_kit::test]
fn a_merge_refused_before_git_runs_shows_in_its_output_only(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AfterMerge;
    cx.executor().allow_parking();
    let h = harness();
    let write = |id: &str, body: String| {
        std::fs::write(h.daemon.workspaces_dir().join(format!("{id}.json")), body).unwrap()
    };
    // "root" is not a git repo (no gitRootPath); "plain" is not a worktree, dragged under it.
    write("root", body("root", None));
    write("nogit", detached_body("nogit", true, "root"));
    write("plain", detached_body("plain", false, "root"));
    publish(&h, &["root", "nogit", "plain"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        ["root", "nogit", "plain"].iter().all(|id| loaded(s, id))
    });
    let merge_refused = |cx: &mut TestAppContext, id: &str, error: &str| {
        let workspace = store.read_with(cx, |s, _| ws(s, id));
        store.update(cx, |s, cx| {
            s.merge_workspace(id, false, AfterMerge::Remove, cx)
        });
        wait_until(cx, &workspace, |w| {
            w.merge_output()
                .is_some_and(|o| o.state == MergeState::Failed)
        });
        let output = workspace
            .read_with(cx, |w, _| w.merge_output().cloned())
            .unwrap();
        assert_eq!(output.output, format!("\nMerge failed: {error}\n"), "{id}");
        // No warning on the workspace (Electron only returned the error to the output).
        assert!(store.read_with(cx, |s, _| loaded(s, id)), "{id}");
    };
    merge_refused(cx, "plain", "Not a worktree workspace");
    merge_refused(cx, "nogit", "Parent workspace not found or not a git repo");

    // Another connection holds the session lock: the merge cannot start.
    let other = futures::executor::block_on(treeterm_core::daemon::DaemonConnection::open(
        &h.rt,
        h.daemon.socket_path(),
    ))
    .unwrap()
    .unwrap();
    let locked =
        futures::executor::block_on(other.lock_session(std::time::Duration::from_secs(600)))
            .unwrap()
            .unwrap();
    assert!(matches!(
        locked,
        treeterm_core::daemon::SessionLockResult::Acquired(_)
    ));
    merge_refused(cx, "nogit", "Session is locked by another window");
}

#[gpui_kit::test]
fn a_cleanup_that_fails_after_the_merge_shows_its_git_output_and_the_error(
    cx: &mut TestAppContext,
) {
    use treeterm_model::session_store::AfterMerge;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feat-locked".into(), false, None, cx)
        })
        .unwrap();
    wait_child(cx, &store, &child);
    wait_until(cx, &store, |s| !s.is_locked());
    let child_ws = store.read_with(cx, |s, _| ws(s, &child));
    let child_path = child_ws.read_with(cx, |w, _| w.workspace().path.clone());
    commit_file(std::path::Path::new(&child_path), "locked.txt", "merged\n");
    // A locked worktree is not removed by `git worktree remove --force`.
    repo.git(&["worktree", "lock", &child_path]);

    store.update(cx, |s, cx| {
        s.merge_workspace(&child, false, AfterMerge::Remove, cx)
    });
    wait_until(cx, &store, |s| {
        matches!(s.entry(&child), Some(WorkspaceEntry::OperationError { .. }))
    });
    let error = store.read_with(cx, |s, _| match s.entry(&child) {
        Some(WorkspaceEntry::OperationError { error, .. }) => error.clone(),
        _ => unreachable!(),
    });
    assert!(
        error.starts_with("Merge succeeded but cleanup failed: "),
        "{error}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path.join("locked.txt")).unwrap(),
        "merged\n"
    );
    wait_until(cx, &child_ws, |w| {
        w.merge_output()
            .is_some_and(|o| o.state == MergeState::Failed)
    });
    let output = child_ws
        .read_with(cx, |w, _| w.merge_output().cloned())
        .unwrap();
    let removal = format!("$ git worktree remove {child_path} --force\n");
    assert!(output.output.contains(&removal), "{}", output.output);
    assert!(
        output.output.contains("locked working tree"),
        "git's reply: {}",
        output.output
    );
    assert!(
        output.output.ends_with(&format!("\n{error}\n")),
        "{}",
        output.output
    );
    repo.git(&["worktree", "unlock", &child_path]);
}

type Events = std::rc::Rc<std::cell::RefCell<Vec<ReviewEvent>>>;

/// Every event `review` emits from now on.
fn record_events(
    cx: &mut TestAppContext,
    review: &Entity<treeterm_model::review::ReviewModel>,
) -> (Events, gpui_kit::Subscription) {
    let events = Events::default();
    let seen = events.clone();
    let subscription = cx.update(|cx| {
        cx.subscribe(review, move |_, event: &ReviewEvent, _| {
            seen.borrow_mut().push(event.clone())
        })
    });
    (events, subscription)
}

fn alerts(events: &Events) -> Vec<String> {
    events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            ReviewEvent::Alert(message) => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// A Review tab on `workspace` with `state`.
fn review_tab(
    cx: &mut TestAppContext,
    workspace: &Entity<WorkspaceStore>,
    state: serde_json::Value,
) -> Entity<treeterm_model::review::ReviewModel> {
    let tab = workspace
        .update(cx, |w, cx| w.add_tab_with("review", state, cx))
        .unwrap();
    let Some(TabContent::Review(review)) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a review tab");
    };
    review
}

/// A detached worktree body under `parent` (`isWorktree` as given).
fn detached_body(name: &str, worktree: bool, parent: &str) -> String {
    serde_json::json!({
        "name": name, "status": "active", "isGitRepo": true, "isWorktree": worktree, "isDetached": true,
        "parentId": parent, "appStates": {}, "metadata": {}, "createdAt": 1, "lastActivity": 1, "parentHash": ""
    })
    .to_string()
}

#[gpui_kit::test]
fn close_and_clean_is_refused_with_an_alert_unless_the_parent_is_a_loaded_repo(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    let write = |id: &str, body: String| {
        std::fs::write(h.daemon.workspaces_dir().join(format!("{id}.json")), body).unwrap()
    };
    // "root" is not a git repo (no gitRootPath); "orphan"'s parent is not in the session;
    // "plain" is not a worktree.
    write("root", body("root", None));
    write("nogit", detached_body("nogit", true, "root"));
    write("orphan", detached_body("orphan", true, "missing"));
    write("plain", detached_body("plain", false, "root"));
    publish(&h, &["root", "nogit", "orphan", "plain"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        ["root", "nogit", "orphan", "plain"]
            .iter()
            .all(|id| loaded(s, id))
    });

    let refusals = [
        (
            "nogit",
            "root",
            "Parent workspace not found or not a git repo",
        ),
        (
            "orphan",
            "missing",
            "Parent workspace not found or not a git repo",
        ),
        ("plain", "root", "Not a worktree workspace"),
    ];
    for (id, parent, error) in refusals {
        let workspace = store.read_with(cx, |s, _| ws(s, id));
        // The tab names its parent, so Close and Clean shows.
        let review = review_tab(
            cx,
            &workspace,
            serde_json::json!({ "parentWorkspaceId": parent }),
        );
        let header = review.read_with(cx, |r, cx| r.header(cx));
        assert!(header.has_parent && header.detached, "{header:?}");
        let (events, _events) = record_events(cx, &review);
        review.update(cx, |r, cx| r.close_and_clean(cx));
        cx.run_until_parked();
        assert_eq!(
            alerts(&events),
            vec![format!("Close failed: {error}")],
            "{id}"
        );
        assert_eq!(
            review.read_with(cx, |r, cx| r.processing(cx)),
            Processing::Idle,
            "{id}"
        );
        assert!(store.read_with(cx, |s, _| loaded(s, id)), "{id} stays");
    }
    assert_eq!(
        store.update(cx, |s, cx| s.close_and_clean_workspace("gone", cx)),
        Err("Workspace not found".to_owned())
    );
}

#[gpui_kit::test]
fn close_and_clean_disables_the_review_until_the_workspace_is_gone(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let child = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "det-close".into(), true, None, cx)
        })
        .unwrap();
    wait_child(cx, &store, &child);
    // The child's creation released the lock (else the removal would be refused).
    wait_until(cx, &store, |s| !s.is_locked());
    let child_ws = store.read_with(cx, |s, _| ws(s, &child));
    let child_dir =
        std::path::PathBuf::from(child_ws.read_with(cx, |w, _| w.workspace().path.clone()));
    let review = review_tab(cx, &child_ws, serde_json::json!({}));
    wait_until(cx, &review, |r| !r.is_loading());
    let header = review.read_with(cx, |r, cx| r.header(cx));
    assert!(header.has_parent && header.detached, "{header:?}");

    let (events, _events) = record_events(cx, &review);
    review.update(cx, |r, cx| r.close_and_clean(cx));
    // "Closing...": every action waits.
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::Removing
    );
    wait_until(cx, &store, |s| s.entry(&child).is_none());
    wait_for_disk(cx, || !child_dir.exists());
    assert!(alerts(&events).is_empty());
    assert!(loaded_now(&store, cx, &root));
}

#[gpui_kit::test]
fn a_close_and_clean_that_cannot_run_shows_on_the_workspace_and_frees_the_review(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    let root = serde_json::json!({
        "name": "root", "status": "active", "isGitRepo": true, "isWorktree": false, "gitBranch": "main",
        "gitRootPath": h.daemon.root().to_string_lossy(), "appStates": {}, "metadata": {}, "createdAt": 1,
        "lastActivity": 1, "parentHash": ""
    });
    std::fs::write(
        h.daemon.workspaces_dir().join("root.json"),
        root.to_string(),
    )
    .unwrap();
    std::fs::write(
        h.daemon.workspaces_dir().join("child.json"),
        detached_body("child", true, "root"),
    )
    .unwrap();
    publish_gone(&h, &["root", "child"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "root") && loaded(s, "child"));
    // Another connection holds the session lock: the removal cannot start.
    let other = futures::executor::block_on(treeterm_core::daemon::DaemonConnection::open(
        &h.rt,
        h.daemon.socket_path(),
    ))
    .unwrap()
    .unwrap();
    let locked =
        futures::executor::block_on(other.lock_session(std::time::Duration::from_secs(600)))
            .unwrap()
            .unwrap();
    assert!(matches!(
        locked,
        treeterm_core::daemon::SessionLockResult::Acquired(_)
    ));
    let child_ws = store.read_with(cx, |s, _| ws(s, "child"));
    let review = review_tab(cx, &child_ws, serde_json::json!({}));
    let (events, _events) = record_events(cx, &review);

    review.update(cx, |r, cx| r.close_and_clean(cx));
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::Removing
    );
    wait_until(cx, &store, |s| {
        matches!(
            s.entry("child"),
            Some(WorkspaceEntry::OperationError { .. })
        )
    });
    let error = store.read_with(cx, |s, _| match s.entry("child") {
        Some(WorkspaceEntry::OperationError { error, .. }) => error.clone(),
        _ => unreachable!(),
    });
    assert_eq!(error, "Session is locked by another window");
    // The failure is the workspace's warning, not an alert; the actions work again.
    assert!(alerts(&events).is_empty());
    assert_eq!(
        review.read_with(cx, |r, cx| r.processing(cx)),
        Processing::Idle
    );
}

/// A temp git repo with one commit, plus cleanup of what tests create for it under the
/// real `~/.treeterm/worktrees/<repo name>/`.
struct TempRepo {
    path: std::path::PathBuf,
    worktrees_home: std::path::PathBuf,
}

impl TempRepo {
    fn new(h: &Harness) -> Self {
        let name = format!("tt-test-{}", uuid::Uuid::new_v4().simple());
        let path = h.daemon.root().join(&name);
        std::fs::create_dir_all(&path).unwrap();
        let repo = Self {
            worktrees_home: dirs::home_dir()
                .unwrap()
                .join(".treeterm/worktrees")
                .join(&name),
            path,
        };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.email", "t@t"]);
        repo.git(&["config", "user.name", "t"]);
        repo.git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.worktrees_home.exists() && std::fs::remove_dir_all(&self.worktrees_home).is_err() {
            eprintln!("could not remove {}", self.worktrees_home.display());
        }
    }
}

fn open_repo_workspace(
    cx: &mut TestAppContext,
    store: &Entity<SessionStore>,
    repo: &TempRepo,
) -> String {
    wait_until(cx, store, |s| matches!(s.state(), SessionState::Live));
    let path = repo.path.to_string_lossy().into_owned();
    let id = store.update(cx, |s, cx| {
        s.open_workspace(path, WorktreeSettings::default(), cx)
    });
    wait_until(cx, store, |s| loaded(s, &id));
    id
}

fn wait_child(cx: &mut TestAppContext, store: &Entity<SessionStore>, id: &str) {
    wait_until(cx, store, |s| {
        loaded(s, id) || matches!(s.entry(id), Some(WorkspaceEntry::Error { .. }))
    });
    let error = store.read_with(cx, |s, _| match s.entry(id) {
        Some(WorkspaceEntry::Error { error, .. }) => Some(error.clone()),
        _ => None,
    });
    if let Some(error) = error {
        panic!("child failed: {error}");
    }
}

#[gpui_kit::test]
fn a_child_can_check_out_an_existing_branch(cx: &mut TestAppContext) {
    use treeterm_model::session_store::{ChildOptions, ChildSource};
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    repo.git(&["branch", "team/feature-y"]);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);

    let child = store
        .update(cx, |s, cx| {
            s.create_child(
                &root,
                ChildSource::ExistingBranch {
                    branch: "team/feature-y".into(),
                },
                ChildOptions::default(),
                cx,
            )
        })
        .unwrap();
    wait_child(cx, &store, &child);
    wait_for_disk(cx, || {
        h.daemon
            .workspaces_dir()
            .join(format!("{child}.json"))
            .exists()
    });
    let disk = file_on_disk(&h, &child);
    assert_eq!(disk["name"], "feature-y");
    assert_eq!(disk["gitBranch"], "team/feature-y");
    assert_eq!(disk["metadata"]["branchIsUserDefined"], "true");
}

fn edge(child: &str, parent: &str) -> ChildEdge {
    ChildEdge {
        child: child.to_owned(),
        parent: parent.to_owned(),
    }
}

#[gpui_kit::test]
fn child_edges_link_loaded_workspaces_to_parents_in_the_session(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let dir = h.daemon.workspaces_dir();
    std::fs::write(dir.join("root.json"), body("root", None)).unwrap();
    std::fs::write(dir.join("child.json"), body("child", Some("root"))).unwrap();
    std::fs::write(dir.join("stray.json"), body("stray", Some("gone"))).unwrap();
    std::fs::write(dir.join("kept.json"), body("kept", Some("broken"))).unwrap();
    publish(&h, &["root", "child", "stray", "kept", "broken"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        ["root", "child", "stray", "kept"]
            .iter()
            .all(|id| loaded(s, id))
            && matches!(s.entry("broken"), Some(WorkspaceEntry::Error { .. }))
    });

    // A parent that is not in the session has no children (the child shows as a root); a
    // failed parent still has its loaded children.
    let edges = cx.read(|cx| store.read(cx).child_edges(cx));
    assert_eq!(
        edges,
        HashSet::from([edge("child", "root"), edge("kept", "broken")])
    );
}

#[gpui_kit::test]
fn a_drop_is_offered_between_loaded_workspaces_and_never_onto_the_dragged_ones_subtree(
    cx: &mut TestAppContext,
) {
    use treeterm_core::tree::DropPosition::{After, Before, Onto};
    cx.executor().allow_parking();
    let h = harness();
    let dir = h.daemon.workspaces_dir();
    std::fs::write(dir.join("root.json"), body("root", None)).unwrap();
    std::fs::write(dir.join("child.json"), body("child", Some("root"))).unwrap();
    std::fs::write(
        dir.join("grandchild.json"),
        body("grandchild", Some("child")),
    )
    .unwrap();
    std::fs::write(dir.join("other.json"), body("other", None)).unwrap();
    publish(&h, &["root", "child", "grandchild", "other", "broken"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        ["root", "child", "grandchild", "other"]
            .iter()
            .all(|id| loaded(s, id))
            && matches!(s.entry("broken"), Some(WorkspaceEntry::Error { .. }))
    });

    cx.read(|cx| {
        let s = store.read(cx);
        // Not on itself, nor onto a workspace under it; before or after one is offered (and
        // ignored on drop).
        assert!(!s.can_drop("root", "root", Before, cx));
        assert!(!s.can_drop("root", "child", Onto, cx));
        assert!(!s.can_drop("root", "grandchild", Onto, cx));
        assert!(s.can_drop("root", "child", Before, cx));
        assert!(s.can_drop("root", "grandchild", After, cx));
        // Onto a sibling, or up onto an ancestor.
        assert!(s.can_drop("root", "other", Onto, cx));
        assert!(s.can_drop("grandchild", "root", Onto, cx));
        // A workspace that is not loaded neither drags nor takes a drop.
        assert!(!s.can_drop("broken", "other", Before, cx));
        assert!(!s.can_drop("other", "broken", Onto, cx));
        assert!(!s.can_drop("other", "gone", After, cx));
    });
}

#[gpui_kit::test]
fn a_quick_fork_resolves_with_its_child_which_opens_a_collapsed_parent(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let mut view = TreeViewState::new(cx.read(|cx| store.read(cx).child_edges(cx)));
    view.toggle(&root);

    let forked = store.update(cx, |s, cx| s.quick_fork(&root, cx));
    let child = recv(cx, forked).unwrap();
    // Resolved once its placeholder is in the session, before git has made the worktree.
    assert!(store.read_with(cx, |s, _| s.entry(&child).is_some()));
    wait_child(cx, &store, &child);
    let file = file_of(cx, &store, &child);
    assert_eq!(file.parent_id.as_deref(), Some(root.as_str()));
    assert!(file.is_worktree);
    // A new branch named after the child, which no branch had before.
    assert_eq!(file.git_branch.as_deref(), Some(file.name.as_str()));
    assert_eq!(
        repo.git(&["branch", "--list", &file.name])
            .trim()
            .trim_start_matches(['*', '+', ' ']),
        file.name
    );

    let edges = cx.read(|cx| store.read(cx).child_edges(cx));
    assert!(edges.contains(&edge(&child, &root)), "{edges:?}");
    view.observe(edges);
    assert!(!view.is_collapsed(&root));
    wait_for_disk(cx, || {
        h.daemon
            .workspaces_dir()
            .join(format!("{child}.json"))
            .exists()
    });
}

#[gpui_kit::test]
fn a_quick_fork_that_cannot_run_says_why_and_adds_nothing(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let repo = TempRepo::new(&h);
    let not_a_repo = h.daemon.root().join("plain");
    std::fs::create_dir_all(&not_a_repo).unwrap();
    let with_root = |name: &str, git_repo: bool, root: &std::path::Path| {
        let mut json: serde_json::Value = serde_json::from_str(&body(name, None)).unwrap();
        json["isGitRepo"] = git_repo.into();
        json["gitRootPath"] = root.to_string_lossy().into_owned().into();
        json.to_string()
    };
    let dir = h.daemon.workspaces_dir();
    // `body` names no git root.
    std::fs::write(dir.join("rootless.json"), body("rootless", None)).unwrap();
    std::fs::write(
        dir.join("unlisted.json"),
        with_root("unlisted", true, &not_a_repo),
    )
    .unwrap();
    std::fs::write(
        dir.join("plain.json"),
        with_root("plain", false, &repo.path),
    )
    .unwrap();
    publish_gone(&h, &["rootless", "unlisted", "plain"]);
    let store = open_store(cx, &h, "client-a");
    wait_until_app(cx, &store, |s, cx| {
        ["rootless", "unlisted", "plain"].iter().all(|id| {
            loaded(s, id)
                && s.git_controller(id).is_some_and(|c| {
                    !c.read(cx).failures().is_empty() && !c.read(cx).is_refreshing()
                })
        })
    });

    let fork = |cx: &mut TestAppContext, id: &str| {
        let forked = store.update(cx, |s, cx| s.quick_fork(id, cx));
        recv(cx, forked)
    };
    assert_eq!(fork(cx, "ws-gone"), Err("Workspace not found".to_owned()));
    assert_eq!(
        fork(cx, "rootless"),
        Err("Workspace has no git root path".to_owned())
    );
    // The branches cannot be listed.
    let unlisted = fork(cx, "unlisted").unwrap_err();
    assert!(unlisted.starts_with("Not a git repository"), "{unlisted}");
    // Listed, but the workspace itself is no repository to branch from.
    assert_eq!(
        fork(cx, "plain"),
        Err("Parent workspace is not a git repository".to_owned())
    );
    assert_eq!(store.read_with(cx, |s, _| s.workspace_ids().count()), 3);
}

/// Adopt `worktree` under `parent`; resolves with the child's id.
fn adopt(
    cx: &mut TestAppContext,
    store: &Entity<SessionStore>,
    parent: &str,
    worktree: &treeterm_core::git::WorktreeInfo,
    options: AdoptOptions,
) -> futures::channel::oneshot::Receiver<Result<String, String>> {
    store.update(cx, |s, cx| {
        s.adopt_worktree(parent, worktree.clone(), options, cx)
    })
}

fn file_of(cx: &mut TestAppContext, store: &Entity<SessionStore>, id: &str) -> WorkspaceFile {
    store.read_with(cx, |s, cx| ws(s, id).read(cx).file().clone())
}

/// The application of a workspace's active tab.
fn first_app(file: &WorkspaceFile) -> String {
    let tab = file.active_tab_id.as_deref().expect("a first tab");
    file.app_states[tab].application_id.clone()
}

#[gpui_kit::test]
fn an_existing_worktree_is_adopted_once_and_named_after_its_branch(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let outside = h.daemon.root().join("outside-wt");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "team/side",
        outside.to_str().unwrap(),
    ]);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let worktree = treeterm_core::git::WorktreeInfo {
        path: outside.to_string_lossy().into_owned(),
        branch: "team/side".into(),
    };

    let opened = adopt(cx, &store, &root, &worktree, AdoptOptions::default());
    assert_eq!(
        store.read_with(cx, |s, _| s.workspace_ids().count()),
        1,
        "no row until it is added"
    );
    let child = recv(cx, opened).unwrap();
    assert!(store.read_with(cx, |s, _| loaded(s, &child)));
    // It is active at once (`addChildWorkspaceFromResult`).
    assert_eq!(
        store.read_with(cx, |s, _| s.active_workspace().map(str::to_owned)),
        Some(child.clone())
    );
    let file = file_of(cx, &store, &child);
    // Named after the branch, not the directory; with no display name the tree shows it.
    assert_eq!(file.name, "team/side");
    assert_eq!(file.display_name(), "team/side");
    assert_eq!(file.parent_id.as_deref(), Some(root.as_str()));
    assert_eq!(
        file.metadata.get("branchIsUserDefined").map(String::as_str),
        Some("true")
    );
    assert!(
        !file.metadata.contains_key("displayName") && !file.metadata.contains_key("description")
    );
    // No default of its own: the global default application.
    assert_eq!(file.settings.default_application_id, "");
    assert_eq!(first_app(&file), "terminal");
    wait_for_disk(cx, || {
        h.daemon
            .workspaces_dir()
            .join(format!("{child}.json"))
            .exists()
    });
    assert_eq!(file_on_disk(&h, &child)["name"], "team/side");
    assert_eq!(file_on_disk(&h, &child)["gitBranch"], "team/side");

    // Refused at once: already open, or no such parent.
    let again = adopt(cx, &store, &root, &worktree, AdoptOptions::default());
    assert_eq!(
        recv(cx, again),
        Err("This worktree is already open".to_owned())
    );
    let orphan = adopt(cx, &store, "ws-gone", &worktree, AdoptOptions::default());
    assert_eq!(
        recv(cx, orphan),
        Err("Parent workspace not found".to_owned())
    );
    assert_eq!(store.read_with(cx, |s, _| s.workspace_ids().count()), 2);
}

#[gpui_kit::test]
fn a_worktree_adopted_twice_at_once_is_added_once(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let outside = h.daemon.root().join("twice-wt");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "twice",
        outside.to_str().unwrap(),
    ]);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let worktree = treeterm_core::git::WorktreeInfo {
        path: outside.to_string_lossy().into_owned(),
        branch: "twice".into(),
    };

    // Both pass the first check; the second sees the first under the lock.
    let first = adopt(cx, &store, &root, &worktree, AdoptOptions::default());
    let second = adopt(cx, &store, &root, &worktree, AdoptOptions::default());
    assert!(recv(cx, first).is_ok());
    assert_eq!(
        recv(cx, second),
        Err("This worktree is already open".to_owned())
    );
    assert_eq!(store.read_with(cx, |s, _| s.workspace_ids().count()), 2);
}

#[gpui_kit::test]
fn an_adopted_worktree_opens_and_passes_on_the_chosen_default_application(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let (side, below) = (
        h.daemon.root().join("side-wt"),
        h.daemon.root().join("below-wt"),
    );
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "side",
        side.to_str().unwrap(),
    ]);
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "below",
        below.to_str().unwrap(),
    ]);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let info = |path: &std::path::Path, branch: &str| treeterm_core::git::WorktreeInfo {
        path: path.to_string_lossy().into_owned(),
        branch: branch.into(),
    };

    let options = AdoptOptions {
        description: Some("notes".into()),
        display_name: Some("Nice".into()),
        default_application_id: Some("filesystem".into()),
    };
    let opened = adopt(cx, &store, &root, &info(&side, "side"), options);
    let child = recv(cx, opened).unwrap();
    let file = file_of(cx, &store, &child);
    assert_eq!((file.name.as_str(), file.display_name()), ("side", "Nice"));
    assert_eq!(
        file.metadata.get("description").map(String::as_str),
        Some("notes")
    );
    assert_eq!(file.settings.default_application_id, "filesystem");
    assert_eq!(first_app(&file), "filesystem");
    wait_for_disk(cx, || {
        h.daemon
            .workspaces_dir()
            .join(format!("{child}.json"))
            .exists()
    });
    assert_eq!(
        file_on_disk(&h, &child)["settings"]["defaultApplicationId"],
        "filesystem"
    );

    // Its own children inherit it.
    let opened = adopt(
        cx,
        &store,
        &child,
        &info(&below, "below"),
        AdoptOptions::default(),
    );
    let grandchild = recv(cx, opened).unwrap();
    let file = file_of(cx, &store, &grandchild);
    assert_eq!(file.settings.default_application_id, "");
    assert_eq!(first_app(&file), "filesystem");
}

/// Open Workspace's "Default Application" (`addWorkspace` with `settings`): the workspace's
/// only tab is that application, it is saved as the workspace's own, and its children
/// inherit it. One this app does not have opens the global default but is saved all the
/// same, as in Electron.
#[gpui_kit::test]
fn opening_with_a_default_application_starts_it_and_its_children_inherit_it(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let side = h.daemon.root().join("files-wt");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "side",
        side.to_str().unwrap(),
    ]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));
    let open = |cx: &mut TestAppContext, path: &std::path::Path, app: &str| {
        let path = path.to_string_lossy().into_owned();
        let settings = WorktreeSettings {
            default_application_id: app.to_owned(),
        };
        let id = store.update(cx, |s, cx| s.open_workspace(path, settings, cx));
        wait_until(cx, &store, |s| loaded(s, &id));
        id
    };

    let root = open(cx, &repo.path, "filesystem");
    let file = file_of(cx, &store, &root);
    assert_eq!(file.settings.default_application_id, "filesystem");
    assert_eq!(file.app_states.len(), 1);
    assert_eq!(first_app(&file), "filesystem");
    assert_eq!(
        file.app_states[file.active_tab_id.as_deref().unwrap()].title,
        "Files"
    );
    wait_for_disk(cx, || {
        h.daemon
            .workspaces_dir()
            .join(format!("{root}.json"))
            .exists()
    });
    assert_eq!(
        file_on_disk(&h, &root)["settings"]["defaultApplicationId"],
        "filesystem"
    );

    let worktree = treeterm_core::git::WorktreeInfo {
        path: side.to_string_lossy().into_owned(),
        branch: "side".into(),
    };
    let opened = adopt(cx, &store, &root, &worktree, AdoptOptions::default());
    let child = recv(cx, opened).unwrap();
    assert_eq!(first_app(&file_of(cx, &store, &child)), "filesystem");

    let plain = h.daemon.root().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let unknown = open(cx, &plain, "webapp-gone");
    let file = file_of(cx, &store, &unknown);
    assert_eq!(first_app(&file), "terminal");
    assert_eq!(file.settings.default_application_id, "webapp-gone");
}

#[gpui_kit::test]
fn adopting_or_auto_opening_while_another_window_holds_the_lock_adds_nothing(
    cx: &mut TestAppContext,
) {
    use treeterm_model::session_store::AutoOpenItem;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let outside = h.daemon.root().join("locked-wt");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "locked",
        outside.to_str().unwrap(),
    ]);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let other = futures::executor::block_on(treeterm_core::daemon::DaemonConnection::open(
        &h.rt,
        h.daemon.socket_path(),
    ))
    .unwrap()
    .unwrap();
    let locked =
        futures::executor::block_on(other.lock_session(std::time::Duration::from_secs(600)))
            .unwrap()
            .unwrap();
    assert!(matches!(
        locked,
        treeterm_core::daemon::SessionLockResult::Acquired(_)
    ));
    let path = outside.to_string_lossy().into_owned();

    let worktree = treeterm_core::git::WorktreeInfo {
        path: path.clone(),
        branch: "locked".into(),
    };
    let refused = adopt(cx, &store, &root, &worktree, AdoptOptions::default());
    assert_eq!(
        recv(cx, refused),
        Err("Session is locked by another window".to_owned())
    );
    let item = AutoOpenItem {
        path,
        branch: "locked".into(),
        parent_path: None,
        display_name: None,
        description: None,
    };
    let refused = store.update(cx, |s, cx| {
        s.auto_open_worktrees(&root, vec![item.clone()], cx)
    });
    assert_eq!(
        recv(cx, refused),
        Err("Session is locked by another window".to_owned())
    );
    // No Loading or Error row was left behind.
    assert_eq!(
        store.read_with(cx, |s, _| s.workspace_ids().cloned().collect::<Vec<_>>()),
        vec![root]
    );

    let unknown = store.update(cx, |s, cx| s.auto_open_worktrees("ws-gone", vec![item], cx));
    assert_eq!(
        recv(cx, unknown),
        Err("Root workspace not found".to_owned())
    );
}

#[gpui_kit::test]
fn an_editor_tab_loads_edits_and_saves_a_file(cx: &mut TestAppContext) {
    use treeterm_model::text_editor::EditorDoc;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let file = h.daemon.root().join("notes.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));

    let path = file.to_string_lossy().into_owned();
    let tab = workspace
        .update(cx, |w, cx| w.open_in_editor(&path, cx))
        .unwrap();
    let Some(TabContent::Editor(editor)) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not an editor tab");
    };
    wait_until(cx, &editor, |e| matches!(e.doc(), EditorDoc::Ready { .. }));
    assert!(
        !editor.read_with(cx, |e, _| e.is_preview()),
        "only markdown opens on its preview"
    );
    editor.update(cx, |e, cx| e.set_content("hello world\n".into(), cx));
    assert!(editor.read_with(cx, |e, _| e.is_dirty()));
    // The tab title marks the unsaved edit at once.
    let title = |cx: &mut TestAppContext| {
        workspace.read_with(cx, |w, _| w.file().app_states[&tab].title.clone())
    };
    assert_eq!(title(cx), "notes.txt \u{2022}");
    editor.update(cx, |e, cx| e.save(cx));
    wait_until(cx, &editor, |e| !e.is_dirty());
    assert_eq!(title(cx), "notes.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello world\n");
    wait_for_disk(cx, || {
        let state = &file_on_disk(&h, "a")["appStates"][&tab]["state"];
        state["status"] == "ready"
            && state["isDirty"] == false
            && state["currentContent"] == "hello world\n"
    });
    assert_eq!(
        file_on_disk(&h, "a")["appStates"][&tab]["title"],
        "notes.txt"
    );
}

#[gpui_kit::test]
fn an_editor_tab_says_why_a_file_did_not_load_or_save(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    use treeterm_model::text_editor::{EditorDoc, SaveState};
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let locked = h.daemon.root().join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    let file = locked.join("notes.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let open = |cx: &mut TestAppContext, path: &std::path::Path| {
        let tab = workspace
            .update(cx, |w, cx| w.open_in_editor(&path.to_string_lossy(), cx))
            .unwrap();
        let Some(TabContent::Editor(editor)) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
        else {
            panic!("not an editor tab");
        };
        wait_until(cx, &editor, |e| !matches!(e.doc(), EditorDoc::Loading));
        editor
    };

    // The daemon's reason, as it gave it.
    let missing = open(cx, &h.daemon.root().join("missing.txt"));
    let EditorDoc::Error(reason) = missing.read_with(cx, |e, _| e.doc().clone()) else {
        panic!("loaded a missing file")
    };
    assert!(reason.contains("No such file"), "{reason}");

    // A directory the daemon cannot write in: the save fails with the daemon's reason.
    let editor = open(cx, &file);
    editor.update(cx, |e, cx| e.set_content("changed\n".into(), cx));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    editor.update(cx, |e, cx| e.save(cx));
    wait_until(cx, &editor, |e| {
        !matches!(e.save_state(), SaveState::Saving)
    });
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let SaveState::Failed(message) = editor.read_with(cx, |e, _| e.save_state().clone()) else {
        panic!("saved")
    };
    assert!(
        message.starts_with("Failed to save: ") && message.contains("denied"),
        "{message}"
    );
    assert!(
        editor.read_with(cx, |e, _| e.is_dirty()),
        "the edit is kept"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello\n");
}

#[gpui_kit::test]
fn the_review_tab_stages_and_commits_uncommitted_changes(cx: &mut TestAppContext) {
    use treeterm_core::git::Staging;
    use treeterm_model::review::{ReviewContent, StageTarget};
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    std::fs::write(repo.path.join("new.txt"), "fresh\n").unwrap();
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let workspace = store.read_with(cx, |s, _| ws(s, &root));

    let tab = workspace
        .update(cx, |w, cx| {
            w.add_tab_with(
                "review",
                serde_json::json!({ "viewMode": "uncommitted" }),
                cx,
            )
        })
        .unwrap();
    let Some(TabContent::Review(review)) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a review tab");
    };
    let staged_files = |content: &ReviewContent, side: Staging| match content {
        ReviewContent::Uncommitted(u) => u
            .changes
            .files
            .iter()
            .filter(|f| f.entry.staged == side)
            .map(|f| f.entry.path.clone())
            .collect(),
        _ => Vec::new(),
    };
    wait_until(cx, &review, |r| {
        staged_files(&r.content(), Staging::Unstaged) == vec!["new.txt".to_owned()]
    });
    // Its diff is read when asked for (its section near the diff's viewport).
    review.update(cx, |r, cx| r.request_files(&["new.txt".to_owned()], cx));
    wait_until(
        cx,
        &review,
        |r| matches!(r.content(), ReviewContent::Uncommitted(u) if u.diffs.is_complete()),
    );
    let ReviewContent::Uncommitted(uncommitted) = review.read_with(cx, |r, _| r.content().clone())
    else {
        unreachable!()
    };
    let patch = uncommitted.diffs.patch();
    assert!(patch.contains("+fresh"), "{patch}");

    review.update(cx, |r, cx| r.stage(StageTarget::File("new.txt".into()), cx));
    wait_until(cx, &review, |r| {
        staged_files(&r.content(), Staging::Staged) == vec!["new.txt".to_owned()]
    });

    review.update(cx, |r, cx| r.commit("   ", cx));
    assert_eq!(
        review.read_with(cx, |r, _| r.commit_op().clone()),
        treeterm_model::review::GitOp::Failed("Commit message is required".into())
    );
    review.update(cx, |r, cx| r.commit("add new file", cx));
    wait_until(cx, &review, |r| match r.content() {
        ReviewContent::Uncommitted(u) => u.changes.files.is_empty(),
        _ => false,
    });
    assert!(repo.git(&["log", "--oneline"]).contains("add new file"));
}

#[gpui_kit::test]
fn active_child_workspaces_count_as_unmerged(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(
        h.daemon.workspaces_dir().join("root.json"),
        body("root", None),
    )
    .unwrap();
    std::fs::write(
        h.daemon.workspaces_dir().join("kid.json"),
        body("kid", Some("root")),
    )
    .unwrap();
    let mut merged: serde_json::Value = serde_json::from_str(&body("done", Some("root"))).unwrap();
    merged["status"] = "merged".into();
    std::fs::write(
        h.daemon.workspaces_dir().join("done.json"),
        merged.to_string(),
    )
    .unwrap();
    publish(&h, &["root", "kid", "done"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        loaded(s, "root") && loaded(s, "kid") && loaded(s, "done")
    });
    let unmerged = cx.read(|cx| store.read(cx).unmerged_sub_workspaces(cx));
    assert_eq!(unmerged, vec![("kid".to_owned(), None)]);
}

#[gpui_kit::test]
fn an_unmerged_worktree_without_a_branch_lists_no_branch(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let write = |id: &str, branch: &str| {
        let mut json: serde_json::Value = serde_json::from_str(&body(id, Some("root"))).unwrap();
        json["isGitRepo"] = true.into();
        json["gitBranch"] = branch.into();
        std::fs::write(
            h.daemon.workspaces_dir().join(format!("{id}.json")),
            json.to_string(),
        )
        .unwrap();
    };
    std::fs::write(
        h.daemon.workspaces_dir().join("root.json"),
        body("root", None),
    )
    .unwrap();
    // Electron records `gitBranch: ""` for a worktree it made without a branch.
    write("nobranch", "");
    write("feature", "feat");
    // In a directory git cannot run in, the loaded bodies keep their branches.
    publish_gone(&h, &["root", "nobranch", "feature"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| {
        loaded(s, "root") && loaded(s, "nobranch") && loaded(s, "feature")
    });
    let mut unmerged = cx.read(|cx| store.read(cx).unmerged_sub_workspaces(cx));
    unmerged.sort();
    assert_eq!(
        unmerged,
        vec![
            ("feature".to_owned(), Some("feat".to_owned())),
            ("nobranch".to_owned(), None)
        ]
    );
}

#[gpui_kit::test]
fn an_ai_harness_tab_is_classified_by_its_analyzer(cx: &mut TestAppContext) {
    use std::sync::Arc;
    use treeterm_core::llm::FakeLlm;
    use treeterm_core::settings::ClassifierProvider;
    use treeterm_model::analyzer::LlmService;
    use treeterm_model::workspace_store::ActivityState;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);

    let mut settings = treeterm_core::settings::from_value(serde_json::json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B",
            "command": "sh -c 'echo \"Allow write to config.toml? (y/n)\"; sleep 60'",
            "isDefault": false, "enableSandbox": false, "allowNetwork": true,
            "backgroundColor": "#1a1a24", "disableScrollbar": false, "keepOnExit": true
        }]}
    }))
    .unwrap();
    settings.llm.api_key = "test-key".into();
    settings.llm.base_url = "http://localhost".into();
    settings.terminal_analyzer.provider = ClassifierProvider::ChatCompletions;
    settings.terminal_analyzer.model = "test-model".into();
    settings.terminal_analyzer.idle_debounce = std::time::Duration::from_millis(300);
    let fake = FakeLlm::default();
    fake.on_complete_chat(|_, _| {
        Ok(r#"{"state":"permission_request","reason":"asks to write config.toml"}"#.into())
    });
    let llm = LlmService::new(Arc::new(fake.clone()), h.rt.clone());
    let conn = h.conn.clone();
    let settings_store = cx.new(|_| SettingsStore::in_memory(settings));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings_store,
            Some(llm),
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));

    let tab = workspace
        .update(cx, |w, cx| w.add_tab("aiharness-bot", cx))
        .unwrap();
    wait_until_app(cx, &workspace, |w, _| w.analyzer(&tab).is_some());
    // The screen settles (first on the shell prompt, then on the question); each idle edge
    // (fake clock) gets the screen classified.
    let asked = || {
        fake.chat_calls().iter().any(|(messages, _)| {
            messages
                .iter()
                .any(|m| m.content.contains("Allow write to config.toml?"))
        })
    };
    for _ in 0..1000 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.run_until_parked();
        if asked()
            && workspace.read_with(cx, |w, _| w.activity(&tab)) == ActivityState::PermissionRequest
        {
            break;
        }
    }
    let screen = workspace.read_with(cx, |w, cx| match w.tab_content(&tab) {
        Some(TabContent::Terminal(t)) => t.read(cx).screen_text(),
        _ => String::new(),
    });
    assert!(
        asked(),
        "the question was never classified; {} calls; screen:\n{screen}",
        fake.chat_calls().len()
    );
    assert_eq!(
        workspace.read_with(cx, |w, _| w.activity(&tab)),
        ActivityState::PermissionRequest
    );
    let analyzer = workspace.read_with(cx, |w, _| w.analyzer(&tab)).unwrap();
    assert_eq!(
        analyzer.read_with(cx, |a, _| a.analyzer().reason().to_owned()),
        "asks to write config.toml"
    );
}

#[gpui_kit::test]
fn a_classifier_configuration_change_or_a_resize_marks_an_ai_harness_working_then_classifies_it_again(
    cx: &mut TestAppContext,
) {
    use std::sync::Arc;
    use treeterm_core::activity::TransitionDetail;
    use treeterm_core::llm::FakeLlm;
    use treeterm_core::settings::ClassifierProvider;
    use treeterm_model::analyzer::LlmService;
    use treeterm_model::workspace_store::ActivityState;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);

    let mut settings = treeterm_core::settings::from_value(serde_json::json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B",
            "command": "sh -c 'echo ready-$((40+2)); exec cat'",
            "isDefault": false, "enableSandbox": false, "allowNetwork": true,
            "backgroundColor": "#1a1a24", "disableScrollbar": false, "keepOnExit": true
        }]}
    }))
    .unwrap();
    settings.llm.api_key = "test-key".into();
    settings.llm.base_url = "http://localhost".into();
    settings.terminal_analyzer.provider = ClassifierProvider::ChatCompletions;
    settings.terminal_analyzer.model = "test-model".into();
    settings.terminal_analyzer.idle_debounce = std::time::Duration::from_millis(300);
    let fake = FakeLlm::default();
    fake.on_complete_chat(|_, _| Ok(r#"{"state":"idle","reason":"waiting"}"#.into()));
    let llm = LlmService::new(Arc::new(fake.clone()), h.rt.clone());
    let conn = h.conn.clone();
    let settings_store = cx.new(|_| SettingsStore::in_memory(settings));
    let traffic = cx.new(ConnectionTraffic::new);
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings_store.clone(),
            Some(llm),
            traffic,
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("aiharness-bot", cx))
        .unwrap();
    wait_until_app(cx, &workspace, |w, _| w.analyzer(&tab).is_some());
    let pump = |cx: &mut TestAppContext, done: &dyn Fn(&mut TestAppContext) -> bool| {
        for _ in 0..1000 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(100));
            cx.run_until_parked();
            if done(cx) {
                return;
            }
        }
        panic!("condition not reached");
    };
    // The harness's screen settles and is classified.
    let analyzer = workspace.read_with(cx, |w, _| w.analyzer(&tab)).unwrap();
    let classified_ready = |cx: &mut TestAppContext| {
        let analyzing = analyzer.read_with(cx, |a, _| a.analyzer().analyzing());
        let last = workspace.read_with(cx, |w, _| {
            w.activity_states().transitions(&tab).last().cloned()
        });
        !analyzing
            && last.is_some_and(|t| match &t.detail {
                TransitionDetail::Classification { snapshot, .. } => {
                    t.to == ActivityState::Idle && snapshot.contains("ready-42")
                }
                _ => false,
            })
    };
    pump(cx, &classified_ready);
    let calls = fake.chat_calls().len();
    let seen = workspace.read_with(cx, |w, _| w.activity_states().transitions(&tab).len());

    let since = |cx: &mut TestAppContext, seen: usize| -> Vec<ActivityState> {
        workspace.read_with(cx, |w, _| {
            w.activity_states().transitions(&tab)[seen..]
                .iter()
                .map(|t| t.to)
                .collect()
        })
    };

    // The unchanged screen goes Working and is classified with the new configuration.
    let add_safe_path = |settings: &mut treeterm_core::settings::Settings| {
        settings.terminal_analyzer.safe_paths.push("/other".into());
    };
    settings_store.update(cx, |s, cx| s.update(add_safe_path, cx));
    pump(cx, &|cx| {
        fake.chat_calls().len() > calls && classified_ready(cx)
    });
    assert_eq!(
        since(cx, seen),
        vec![ActivityState::Working, ActivityState::Idle]
    );
    assert_eq!(fake.chat_calls().len(), calls + 1);

    // A resize changes the screen though the program prints nothing: it is classified too.
    let Some(TabContent::Terminal(terminal)) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        unreachable!()
    };
    let calls = fake.chat_calls().len();
    let seen = workspace.read_with(cx, |w, _| w.activity_states().transitions(&tab).len());
    terminal.update(cx, |t, _| {
        t.fit(treeterm_term::core::GridSize { cols: 80, rows: 20 })
    });
    pump(cx, &|cx| {
        fake.chat_calls().len() > calls && classified_ready(cx)
    });
    assert_eq!(
        since(cx, seen),
        vec![ActivityState::Working, ActivityState::Idle]
    );
}

#[gpui_kit::test]
fn every_classification_is_logged_also_when_the_state_stays_the_same(cx: &mut TestAppContext) {
    use std::sync::Arc;
    use treeterm_core::activity::TransitionDetail;
    use treeterm_core::llm::FakeLlm;
    use treeterm_core::settings::ClassifierProvider;
    use treeterm_model::analyzer::LlmService;
    use treeterm_model::workspace_store::ActivityState;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);

    let mut settings = treeterm_core::settings::from_value(serde_json::json!({
        "aiHarness": { "instances": [{
            "id": "bot", "name": "Bot", "icon": "B",
            "command": "sh -c 'echo one; sleep 1; echo two; sleep 60'",
            "isDefault": false, "enableSandbox": false, "allowNetwork": true,
            "backgroundColor": "#1a1a24", "disableScrollbar": false, "keepOnExit": true
        }]}
    }))
    .unwrap();
    settings.llm.api_key = "test-key".into();
    settings.llm.base_url = "http://localhost".into();
    settings.terminal_analyzer.provider = ClassifierProvider::ChatCompletions;
    settings.terminal_analyzer.model = "test-model".into();
    settings.terminal_analyzer.idle_debounce = std::time::Duration::from_millis(300);
    let fake = FakeLlm::default();
    fake.on_complete_chat(|_, _| Ok(r#"{"state":"idle","reason":"nothing to do"}"#.into()));
    let llm = LlmService::new(Arc::new(fake.clone()), h.rt.clone());
    let conn = h.conn.clone();
    let settings_store = cx.new(|_| SettingsStore::in_memory(settings));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings_store,
            Some(llm),
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));

    let tab = workspace
        .update(cx, |w, cx| w.add_tab("aiharness-bot", cx))
        .unwrap();
    // Output no longer marks the tab Working: classification follows classification.
    workspace.update(cx, |w, cx| w.set_idle_detector_enabled(&tab, false, cx));
    wait_until_app(cx, &workspace, |w, _| w.analyzer(&tab).is_some());
    let is_classified = |detail: &TransitionDetail| matches!(detail, TransitionDetail::Classification { reason, .. } if reason == "nothing to do");
    let classified = |cx: &mut TestAppContext| {
        workspace.read_with(cx, |w, _| {
            let log = w.activity_states().transitions(&tab);
            log.iter()
                .filter(|t| is_classified(&t.detail))
                .cloned()
                .collect::<Vec<_>>()
        })
    };
    // Each screen that settles (`one`, then `two` a second later) is classified Idle again.
    for _ in 0..1000 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.run_until_parked();
        if classified(cx).len() >= 2 {
            break;
        }
    }
    let classifications = classified(cx);
    assert!(
        classifications.len() >= 2,
        "{} logged, {} calls",
        classifications.len(),
        fake.chat_calls().len()
    );
    for transition in &classifications {
        assert_eq!(
            (transition.from, transition.to),
            (ActivityState::Idle, ActivityState::Idle)
        );
    }

    // Activity History lists (and counts) every one of them.
    let history_tab = workspace
        .update(cx, |w, cx| w.open_activity_history(&tab, cx))
        .unwrap();
    let Some(TabContent::AnalyzerHistory(history)) =
        workspace.read_with(cx, |w, _| w.tab_content(&history_tab))
    else {
        panic!("not a history tab")
    };
    let listed = history.read_with(cx, |h, cx| h.transitions(cx));
    assert_eq!(
        listed.len(),
        workspace.read_with(cx, |w, _| w.activity_states().transitions(&tab).len())
    );
    assert!(listed.iter().filter(|t| is_classified(&t.detail)).count() >= 2);
}

#[gpui_kit::test]
fn finished_work_in_an_unviewed_workspace_is_marked_unread_until_viewed(cx: &mut TestAppContext) {
    use treeterm_model::workspace_store::ActivityState;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    std::fs::write(h.daemon.workspaces_dir().join("b.json"), body("b", None)).unwrap();
    publish(&h, &["a", "b"]);
    let mut settings = treeterm_core::settings::Settings::default();
    settings.terminal_analyzer.idle_debounce = std::time::Duration::from_millis(300);
    let conn = h.conn.clone();
    let settings_store = cx.new(|_| SettingsStore::in_memory(settings));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings_store,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    let recorded = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = recorded.clone();
    cx.update(|cx| {
        cx.subscribe(&store, move |_, event: &SessionEvent, _| {
            if let SessionEvent::AttentionRecorded(id) = event {
                sink.borrow_mut().push(id.clone());
            }
        })
        .detach()
    });
    wait_until(cx, &store, |s| loaded(s, "a") && loaded(s, "b"));
    // Not shown, the session's active workspace (its first) is not viewed.
    assert_eq!(
        store
            .read_with(cx, |s, _| s.active_workspace().map(str::to_owned))
            .as_deref(),
        Some("a")
    );
    assert_eq!(
        store.read_with(cx, |s, _| s.viewed_workspace().map(str::to_owned)),
        None
    );
    // The window shows the session.
    store.update(cx, |s, cx| s.set_shown(true, cx));
    assert_eq!(
        store
            .read_with(cx, |s, _| s.viewed_workspace().map(str::to_owned))
            .as_deref(),
        Some("a")
    );
    let b = store.read_with(cx, |s, _| ws(s, "b"));
    let tab = b.update(cx, |w, cx| w.add_tab("terminal", cx)).unwrap();
    wait_until_app(cx, &b, |w, _| {
        matches!(w.tab_content(&tab), Some(TabContent::Terminal(_)))
    });
    let Some(TabContent::Terminal(terminal)) = b.read_with(cx, |w, _| w.tab_content(&tab)) else {
        unreachable!()
    };
    // Let the shell print its prompt and that first burst settle (not reported as work).
    wait_until_app(cx, &terminal, |t, _| !t.screen_text().trim().is_empty());
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.run_until_parked();
    }
    terminal.update(cx, |t, cx| {
        t.set_focused(true, cx);
        t.write_input(b"echo attention-check\r", cx);
    });
    for _ in 0..300 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.run_until_parked();
        if !recorded.borrow().is_empty() {
            break;
        }
    }
    // A short burst goes Working → Idle within one update; the transitions show it.
    let went_through_working = b.read_with(cx, |w, _| {
        w.activity_states()
            .transitions(&tab)
            .iter()
            .any(|t| t.to == ActivityState::Working)
    });
    assert!(
        went_through_working,
        "the command's output never counted as work"
    );
    assert_eq!(*recorded.borrow(), vec!["b".to_owned()]);
    assert!(b.read_with(cx, |w, _| w.has_unread_attention()));
    wait_for_disk(cx, || {
        file_on_disk(&h, "b")["metadata"]["workspaceAttention"].is_string()
    });

    // Made active while another session is shown, it is not viewed yet: still unread.
    store.update(cx, |s, cx| s.set_shown(false, cx));
    store.update(cx, |s, cx| s.set_active_workspace("b".into(), cx));
    assert_eq!(
        store.read_with(cx, |s, _| s.viewed_workspace().map(str::to_owned)),
        None
    );
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        cx.run_until_parked();
    }
    assert!(b.read_with(cx, |w, _| w.has_unread_attention()));
    // Shown, it is viewed, and marked read.
    store.update(cx, |s, cx| s.set_shown(true, cx));
    wait_until_app(cx, &b, |w, _| !w.has_unread_attention());
    wait_for_disk(cx, || {
        let raw = file_on_disk(&h, "b")["metadata"]["workspaceAttention"]
            .as_str()
            .map(str::to_owned);
        raw.and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .is_some_and(|a| a["revision"] == a["acknowledgedRevision"])
    });
}

/// A terminal tab added to `workspace`, attached, its shell prompt settled (that first burst
/// is not reported as work).
fn settled_terminal(
    cx: &mut TestAppContext,
    workspace: &Entity<WorkspaceStore>,
) -> (String, Entity<treeterm_model::terminal::TerminalModel>) {
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("terminal", cx))
        .unwrap();
    wait_until_app(cx, workspace, |w, _| terminal_of(w, &tab).is_some());
    let terminal = workspace
        .read_with(cx, |w, _| terminal_of(w, &tab))
        .unwrap();
    wait_until_app(cx, &terminal, |t, _| !t.screen_text().trim().is_empty());
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.run_until_parked();
    }
    (tab, terminal)
}

/// Run `command` in `tab`'s `terminal` and pump until its output went Working and settled
/// back to Idle.
fn run_until_settled(
    cx: &mut TestAppContext,
    workspace: &Entity<WorkspaceStore>,
    tab: &str,
    terminal: &Entity<treeterm_model::terminal::TerminalModel>,
    command: &str,
) {
    use treeterm_model::workspace_store::ActivityState;
    let before = workspace.read_with(cx, |w, _| w.activity_states().transitions(tab).len());
    terminal.update(cx, |t, cx| {
        t.set_focused(true, cx);
        t.write_input(format!("{command}\r").as_bytes(), cx);
    });
    for _ in 0..300 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.run_until_parked();
        let settled = workspace.read_with(cx, |w, _| {
            let since = &w.activity_states().transitions(tab)[before..];
            since.iter().any(|t| t.to == ActivityState::Working)
                && w.activity(tab) == ActivityState::Idle
        });
        if settled {
            return;
        }
    }
    panic!("`{command}` never went Working and back to Idle");
}

#[gpui_kit::test]
fn finished_work_is_not_marked_unread_while_the_connection_is_down(cx: &mut TestAppContext) {
    use treeterm_model::session_store::ConnectionStatus;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let mut settings = treeterm_core::settings::Settings::default();
    settings.terminal_analyzer.idle_debounce = std::time::Duration::from_millis(300);
    let conn = h.conn.clone();
    let settings_store = cx.new(|_| SettingsStore::in_memory(settings));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings_store,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    let recorded = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = recorded.clone();
    cx.update(|cx| {
        cx.subscribe(&store, move |_, event: &SessionEvent, _| {
            if let SessionEvent::AttentionRecorded(id) = event {
                sink.borrow_mut().push(id.clone());
            }
        })
        .detach()
    });
    // The window shows no session: no workspace is viewed.
    wait_until(cx, &store, |s| loaded(s, "a"));
    let a = store.read_with(cx, |s, _| ws(s, "a"));
    let (tab_a, terminal_a) = settled_terminal(cx, &a);

    // The connection goes down: work that finishes meanwhile is neither marked nor rung.
    store.update(cx, |s, cx| {
        s.set_connection_status(ConnectionStatus::Disconnected, cx)
    });
    run_until_settled(cx, &a, &tab_a, &terminal_a, "echo while-down");
    assert!(recorded.borrow().is_empty());
    assert!(!a.read_with(cx, |w, _| w.has_unread_attention()));

    // Nor in a workspace added while it is down.
    let path = h.daemon.root().to_string_lossy().into_owned();
    let file =
        treeterm_core::wire::workspace_file::parse_workspace_file(body("b", None).as_bytes())
            .unwrap();
    store.update(cx, |s, cx| {
        drop(s.add_workspace(
            Workspace {
                id: "b".into(),
                path,
                file,
            },
            cx,
        ))
    });
    let b = store.read_with(cx, |s, _| ws(s, "b"));
    let (tab_b, terminal_b) = settled_terminal(cx, &b);
    run_until_settled(cx, &b, &tab_b, &terminal_b, "echo added-while-down");
    assert!(recorded.borrow().is_empty());
    assert!(!b.read_with(cx, |w, _| w.has_unread_attention()));

    // Back up, attention resumes.
    store.update(cx, |s, cx| {
        s.set_connection_status(ConnectionStatus::Connected, cx)
    });
    run_until_settled(cx, &b, &tab_b, &terminal_b, "echo back-up");
    assert_eq!(*recorded.borrow(), vec!["b".to_owned()]);
    assert!(b.read_with(cx, |w, _| w.has_unread_attention()));
}

fn attention(revision: &str, acknowledged_revision: &str) -> WorkspaceAttention {
    WorkspaceAttention {
        revision: revision.to_owned(),
        acknowledged_revision: acknowledged_revision.to_owned(),
    }
}

fn attention_here(s: &SessionStore, cx: &gpui_kit::App, id: &str) -> WorkspaceAttention {
    workspace_attention(&ws(s, id).read(cx).file().metadata).unwrap()
}

fn attention_on_disk(h: &Harness, id: &str) -> WorkspaceAttention {
    match file_on_disk(h, id)["metadata"]["workspaceAttention"].as_str() {
        Some(raw) => serde_json::from_str(raw).unwrap(),
        None => WorkspaceAttention::default(),
    }
}

/// Pump for a while, then the file still holds `body`: nobody wrote again.
fn assert_disk_settled(cx: &mut TestAppContext, h: &Harness, id: &str, body: &serde_json::Value) {
    for _ in 0..30 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(file_on_disk(h, id), *body, "the body was written again");
}

#[gpui_kit::test]
fn attention_edits_this_window_committed_are_not_replayed_over_another_writers_body(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let first = open_store(cx, &h, "client-a");
    let second = open_store(cx, &h, "client-b");
    wait_until(cx, &first, |s| loaded(s, "a"));
    wait_until(cx, &second, |s| loaded(s, "a"));
    let wa = first.read_with(cx, |s, _| ws(s, "a"));
    let wb = second.read_with(cx, |s, _| ws(s, "a"));

    // Unread, read, unread again: each edit is written and its echo commits it.
    wa.update(cx, |w, cx| w.record_attention(cx));
    let r1 = first
        .read_with(cx, |s, cx| attention_here(s, cx, "a"))
        .revision;
    wait_for_disk(cx, || attention_on_disk(&h, "a") == attention(&r1, ""));
    wa.update(cx, |w, cx| w.acknowledge_attention(&r1, cx));
    wait_for_disk(cx, || attention_on_disk(&h, "a") == attention(&r1, &r1));
    wa.update(cx, |w, cx| w.record_attention(cx));
    let r2 = first
        .read_with(cx, |s, cx| attention_here(s, cx, "a"))
        .revision;
    wait_for_disk(cx, || attention_on_disk(&h, "a") == attention(&r2, &r1));
    wait_until_app(cx, &second, |s, cx| {
        attention_here(s, cx, "a") == attention(&r2, &r1)
    });

    // Another window's edit on top: the first window adopts it as is. Re-applying its
    // committed "unread r1" would roll the marker back to r1, which reads as read.
    wb.update(cx, |w, cx| w.update_metadata("displayName", "x", cx));
    wait_until_app(cx, &first, |s, cx| {
        ws(s, "a")
            .read(cx)
            .file()
            .metadata
            .get("displayName")
            .map(String::as_str)
            == Some("x")
    });
    let disk = file_on_disk(&h, "a");
    assert_disk_settled(cx, &h, "a", &disk);
    assert_eq!(attention_on_disk(&h, "a"), attention(&r2, &r1));
    assert_eq!(
        first.read_with(cx, |s, cx| attention_here(s, cx, "a")),
        attention(&r2, &r1)
    );
    assert!(wa.read_with(cx, |w, _| w.has_unread_attention()));
}

#[gpui_kit::test]
fn an_unread_marker_edit_shows_as_saving_until_its_write_is_seen(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let wa = store.read_with(cx, |s, _| ws(s, "a"));
    // What the rows draw after each change they are told of.
    let drawn = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = drawn.clone();
    cx.update(|cx| {
        cx.observe(&wa, move |w, cx| {
            sink.borrow_mut().push(w.read(cx).attention_pending())
        })
        .detach()
    });
    let last_drawn = || drawn.borrow().last().copied();
    assert!(!wa.read_with(cx, |w, _| w.attention_pending()));

    // Marked unread: "Saving workspace attention" until the write's own echo commits it.
    wa.update(cx, |w, cx| w.record_attention(cx));
    assert_eq!(last_drawn(), Some(true));
    let r1 = store
        .read_with(cx, |s, cx| attention_here(s, cx, "a"))
        .revision;
    wait_until(cx, &wa, |w| !w.attention_pending());
    assert_eq!(attention_on_disk(&h, "a"), attention(&r1, ""));
    assert_eq!(
        last_drawn(),
        Some(false),
        "the rows are told the edit is saved"
    );

    // Marked read: the same.
    wa.update(cx, |w, cx| w.acknowledge_attention(&r1, cx));
    assert_eq!(last_drawn(), Some(true));
    wait_until(cx, &wa, |w| !w.attention_pending());
    assert_eq!(attention_on_disk(&h, "a"), attention(&r1, &r1));
    assert_eq!(last_drawn(), Some(false));

    // An edit that changes nothing writes nothing: it stays pending until the next write
    // carries it.
    wa.update(cx, |w, cx| w.acknowledge_attention("stale", cx));
    assert_eq!(last_drawn(), Some(true));
    wa.update(cx, |w, cx| w.update_metadata("displayName", "x", cx));
    wait_until(cx, &wa, |w| !w.attention_pending());
    assert_eq!(last_drawn(), Some(false));
    assert_eq!(attention_on_disk(&h, "a"), attention(&r1, &r1));
}

#[gpui_kit::test]
fn another_windows_newer_unread_marker_survives_this_windows_committed_one(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let first = open_store(cx, &h, "client-a");
    let second = open_store(cx, &h, "client-b");
    wait_until(cx, &first, |s| loaded(s, "a"));
    wait_until(cx, &second, |s| loaded(s, "a"));
    let wa = first.read_with(cx, |s, _| ws(s, "a"));
    let wb = second.read_with(cx, |s, _| ws(s, "a"));

    wa.update(cx, |w, cx| w.record_attention(cx));
    let r1 = first
        .read_with(cx, |s, cx| attention_here(s, cx, "a"))
        .revision;
    wait_for_disk(cx, || attention_on_disk(&h, "a") == attention(&r1, ""));
    wait_until_app(cx, &second, |s, cx| {
        attention_here(s, cx, "a") == attention(&r1, "")
    });

    wb.update(cx, |w, cx| w.record_attention(cx));
    let r3 = second
        .read_with(cx, |s, cx| attention_here(s, cx, "a"))
        .revision;
    assert_ne!(r3, r1);
    wait_until_app(cx, &first, |s, cx| {
        attention_here(s, cx, "a") == attention(&r3, "")
    });
    let disk = file_on_disk(&h, "a");
    assert_disk_settled(cx, &h, "a", &disk);
    assert_eq!(attention_on_disk(&h, "a"), attention(&r3, ""));
    assert_eq!(
        first.read_with(cx, |s, cx| attention_here(s, cx, "a")),
        attention(&r3, "")
    );
}

#[gpui_kit::test]
fn unread_markers_recorded_by_two_windows_at_once_settle_on_one(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let first = open_store(cx, &h, "client-a");
    let second = open_store(cx, &h, "client-b");
    wait_until(cx, &first, |s| loaded(s, "a"));
    wait_until(cx, &second, |s| loaded(s, "a"));
    let wa = first.read_with(cx, |s, _| ws(s, "a"));
    let wb = second.read_with(cx, |s, _| ws(s, "a"));

    // Same tick: one write loses the CAS race and its marker is written again on the winner.
    wa.update(cx, |w, cx| w.record_attention(cx));
    wb.update(cx, |w, cx| w.record_attention(cx));
    let ra = first
        .read_with(cx, |s, cx| attention_here(s, cx, "a"))
        .revision;
    let rb = second
        .read_with(cx, |s, cx| attention_here(s, cx, "a"))
        .revision;
    wait_until_app(cx, &first, |s, cx| {
        let disk = attention_on_disk(&h, "a");
        attention_here(s, cx, "a") == disk && attention_here(second.read(cx), cx, "a") == disk
    });
    let disk = file_on_disk(&h, "a");
    assert_disk_settled(cx, &h, "a", &disk);
    let settled = attention_on_disk(&h, "a");
    assert!(
        settled == attention(&ra, "") || settled == attention(&rb, ""),
        "{settled:?}"
    );
    for window in [&first, &second] {
        assert_eq!(
            window.read_with(cx, |s, cx| attention_here(s, cx, "a")),
            settled
        );
    }
}

#[gpui_kit::test]
fn a_body_with_unreadable_attention_is_rejected(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let path = h.daemon.workspaces_dir().join("a.json");
    std::fs::write(&path, body("a", None)).unwrap();
    publish(&h, &["a"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));

    let mut bad: serde_json::Value = serde_json::from_str(&body("renamed", None)).unwrap();
    bad["metadata"]["workspaceAttention"] = "nope".into();
    std::fs::write(&path, bad.to_string()).unwrap();
    wait_until(cx, &store, |s| {
        matches!(s.entry("a"), Some(WorkspaceEntry::OperationError { .. }))
    });
    let (workspace, error) = store.read_with(cx, |s, _| match s.entry("a") {
        Some(WorkspaceEntry::OperationError { store, error }) => (store.clone(), error.clone()),
        _ => unreachable!(),
    });
    assert!(
        error.starts_with("Invalid workspace file: invalid workspace attention metadata:"),
        "{error}"
    );
    // Nothing of it was applied.
    workspace.read_with(cx, |w, _| {
        assert_eq!(w.file().name, "a");
        assert!(!w.file().metadata.contains_key("workspaceAttention"));
        assert!(!w.has_unread_attention());
    });
}

#[gpui_kit::test]
fn an_unparsable_body_is_rejected_with_the_parsers_message_once(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let path = h.daemon.workspaces_dir().join("a.json");
    std::fs::write(&path, body("a", None)).unwrap();
    publish(&h, &["a"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));

    std::fs::write(&path, "{").unwrap();
    wait_until(cx, &store, |s| {
        matches!(s.entry("a"), Some(WorkspaceEntry::OperationError { .. }))
    });
    let error = store.read_with(cx, |s, _| match s.entry("a") {
        Some(WorkspaceEntry::OperationError { error, .. }) => error.clone(),
        _ => unreachable!(),
    });
    assert!(error.starts_with("Invalid workspace file: "), "{error}");
    assert_eq!(
        error
            .to_lowercase()
            .matches("invalid workspace file")
            .count(),
        1,
        "{error}"
    );
}

/// A session over `conn` whose workspace `a` is loaded, with a Web App instance
/// (`webapp-py`) running `command`. The session must outlive the workspace's use.
fn web_app_workspace(
    cx: &mut TestAppContext,
    h: &Harness,
    conn: DaemonConnection,
    command: &str,
) -> (Entity<SessionStore>, Entity<WorkspaceStore>) {
    let (store, workspace, _) = web_app_session(cx, h, conn, command);
    (store, workspace)
}

/// [`web_app_workspace`], with the settings the session follows.
fn web_app_session(
    cx: &mut TestAppContext,
    h: &Harness,
    conn: DaemonConnection,
    command: &str,
) -> (
    Entity<SessionStore>,
    Entity<WorkspaceStore>,
    Entity<SettingsStore>,
) {
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(h, &["a"]);
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "webApp": { "instances": [{
            "id": "py", "name": "Py", "icon": "P", "command": command, "isDefault": false, "keepOnExit": false
        }]}
    }))
    .unwrap();
    let settings_store = cx.new(|_| SettingsStore::in_memory(settings));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings_store.clone(),
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    (store, workspace, settings_store)
}

/// A Web App tab whose server's port is already known (1: nothing answers there).
fn web_app_on_port_1(
    cx: &mut TestAppContext,
    workspace: &Entity<WorkspaceStore>,
) -> (String, Entity<treeterm_model::web_app::WebAppModel>) {
    let port = serde_json::json!({ "port": { "status": "assigned", "port": 1 } });
    let tab = workspace
        .update(cx, |w, cx| w.add_tab_with("webapp-py", port, cx))
        .unwrap();
    let Some(TabContent::WebApp { app, .. }) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a web app tab");
    };
    (tab, app)
}

/// What a Web App tab's Shell sub-tab shows.
fn server_terminal(
    cx: &mut TestAppContext,
    workspace: &Entity<WorkspaceStore>,
    tab: &str,
) -> String {
    shell_shows(workspace.read_with(cx, |w, _| w.tab_content(tab)))
}

/// What the Shell sub-tab of a tab with `content` shows.
fn shell_shows(content: Option<TabContent>) -> String {
    use treeterm_model::workspace_store::ServerTerminal;
    match content {
        Some(TabContent::WebApp {
            server: ServerTerminal::Starting,
            ..
        }) => "starting".to_owned(),
        Some(TabContent::WebApp {
            server: ServerTerminal::Attached(_),
            ..
        }) => "attached".to_owned(),
        Some(TabContent::WebApp {
            server: ServerTerminal::Failed(error),
            ..
        }) => format!("failed: {error}"),
        Some(_) => "not a web app".to_owned(),
        None => "gone".to_owned(),
    }
}

/// The terminal a Web App tab's Shell sub-tab shows; it must be attached.
fn attached_server_terminal(
    cx: &mut TestAppContext,
    workspace: &Entity<WorkspaceStore>,
    tab: &str,
) -> Entity<treeterm_model::terminal::TerminalModel> {
    use treeterm_model::workspace_store::ServerTerminal;
    match workspace.read_with(cx, |w, _| w.tab_content(tab)) {
        Some(TabContent::WebApp {
            server: ServerTerminal::Attached(terminal),
            ..
        }) => terminal,
        other => panic!(
            "the server's terminal is not attached: {}",
            shell_shows(other)
        ),
    }
}

/// The ids of the PTYs the daemon runs.
fn pty_ids(h: &Harness) -> Vec<String> {
    let sessions = futures::executor::block_on(h.conn.list_pty_sessions())
        .unwrap()
        .unwrap();
    sessions.into_iter().map(|session| session.id).collect()
}

/// What the Shell sub-tab showed each time `app`'s start-up asked for its server's terminal
/// (the store's own handler has run by then).
fn server_terminal_requests(
    cx: &mut TestAppContext,
    workspace: &Entity<WorkspaceStore>,
    tab: &str,
    app: &Entity<treeterm_model::web_app::WebAppModel>,
) -> (
    std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    gpui_kit::Subscription,
) {
    use treeterm_model::web_app::WebAppEvent;
    let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (seen, workspace, tab) = (requests.clone(), workspace.clone(), tab.to_owned());
    let subscription = cx.update(|cx| {
        cx.subscribe(app, move |_, event: &WebAppEvent, cx| match event {
            WebAppEvent::ServerPtyNeeded(_) => seen
                .borrow_mut()
                .push(shell_shows(workspace.read(cx).tab_content(&tab))),
            WebAppEvent::PortAssigned(_) | WebAppEvent::LocalPortAssigned(_) => {}
        })
    });
    (requests, subscription)
}

#[gpui_kit::test]
fn a_web_app_gets_a_free_port_starts_its_server_and_is_ready(cx: &mut TestAppContext) {
    use treeterm_model::web_app::WebAppPhase;
    cx.executor().allow_parking();
    let h = harness();
    let (_session, workspace) = web_app_workspace(
        cx,
        &h,
        h.conn.clone(),
        "python3 -m http.server $PORT --bind 127.0.0.1",
    );
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("webapp-py", cx))
        .unwrap();
    let Some(TabContent::WebApp { app, .. }) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a web app tab");
    };
    // Real time: curl probes run on the daemon, the poll interval on the executor clock.
    let mut phase = WebAppPhase::AllocatingPort;
    for _ in 0..600 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        phase = app.read_with(cx, |a, _| a.phase().clone());
        if matches!(phase, WebAppPhase::Ready { .. } | WebAppPhase::Error(_)) {
            break;
        }
    }
    let port = app
        .read_with(cx, |a, _| a.port())
        .expect("a port was assigned");
    let home = format!("http://localhost:{port}/");
    assert_eq!(phase, WebAppPhase::Ready { home: home.clone() });
    assert!((20000..45000).contains(&port));
    wait_for_disk(cx, || {
        file_on_disk(&h, "a")["appStates"][&tab]["state"]["port"]["port"] == port
    });
    assert_eq!(server_terminal(cx, &workspace, &tab), "attached");

    // The page opens for the first time, on the start page: the tab remembers none yet.
    assert_eq!(app.read_with(cx, |a, _| a.page_mount()), 1);
    let page_url =
        |cx: &mut TestAppContext| workspace.read_with(cx, |w, _| w.page_url(&tab, &home));
    assert_eq!(page_url(cx), Ok(home.clone()));
    // Each page it goes to on the server is remembered (`rememberPage`), in the tab's state.
    workspace.update(cx, |w, cx| {
        w.remember_page(&tab, &home, &format!("{home}docs/?q=1#intro"), cx)
    });
    wait_for_disk(cx, || {
        file_on_disk(&h, "a")["appStates"][&tab]["state"]["path"] == "/docs/?q=1#intro"
    });
    assert_eq!(page_url(cx), Ok(format!("{home}docs/?q=1#intro")));
    // Retry runs the start-up again, through "Finding a free port…": the page opens anew,
    // on the page remembered.
    app.update(cx, |a, cx| a.retry(cx));
    assert_eq!(
        app.read_with(cx, |a, _| a.phase().clone()),
        WebAppPhase::AllocatingPort
    );
    wait_until(cx, &app, |a| matches!(a.phase(), WebAppPhase::Ready { .. }));
    assert_eq!(
        app.read_with(cx, |a, _| (a.phase().clone(), a.page_mount())),
        (WebAppPhase::Ready { home: home.clone() }, 2)
    );
    assert_eq!(page_url(cx), Ok(format!("{home}docs/?q=1#intro")));
}

#[gpui_kit::test]
fn a_web_app_tab_reopens_on_the_page_it_remembers(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let (_session, workspace) = web_app_workspace(cx, &h, h.conn.clone(), "sleep 300");
    // A path remembered by an earlier run (or by Electron), on the page's origin this time.
    let state =
        serde_json::json!({ "port": { "status": "assigned", "port": 1 }, "path": "/x?y#z" });
    let tab = workspace
        .update(cx, |w, cx| w.add_tab_with("webapp-py", state, cx))
        .unwrap();
    let page_url = |cx: &mut TestAppContext, home: &str| {
        workspace.read_with(cx, |w, _| w.page_url(&tab, home))
    };
    assert_eq!(
        page_url(cx, "http://localhost:24567/"),
        Ok("http://localhost:24567/x?y#z".to_owned())
    );
    // A page on another origin is not remembered: it could not be opened on top of the start page.
    workspace.update(cx, |w, cx| {
        w.remember_page(
            &tab,
            "http://localhost:24567/",
            "http://localhost:4000/a",
            cx,
        )
    });
    assert_eq!(
        page_url(cx, "http://localhost:24567/"),
        Ok("http://localhost:24567/x?y#z".to_owned())
    );
    workspace.update(cx, |w, cx| {
        w.remember_page(
            &tab,
            "http://localhost:24567/",
            "http://localhost:24567/",
            cx,
        )
    });
    assert_eq!(
        page_url(cx, "http://localhost:31000/"),
        Ok("http://localhost:31000/".to_owned())
    );
    // Tabs saved before the path was remembered have none: the start page.
    let old = workspace
        .update(cx, |w, cx| {
            w.add_tab_with(
                "webapp-py",
                serde_json::json!({ "port": { "status": "assigned", "port": 1 } }),
                cx,
            )
        })
        .unwrap();
    assert_eq!(
        workspace.read_with(cx, |w, _| w.page_url(&old, "http://localhost:24567/")),
        Ok("http://localhost:24567/".to_owned())
    );
}

#[gpui_kit::test]
fn a_web_app_with_its_port_waits_for_its_server_terminal_before_its_server(
    cx: &mut TestAppContext,
) {
    use treeterm_model::web_app::WebAppPhase;
    cx.executor().allow_parking();
    let h = harness();
    let (_session, workspace) = web_app_workspace(cx, &h, h.conn.clone(), "echo serving on $PORT");
    let (tab, app) = web_app_on_port_1(cx, &workspace);
    // A known port still starts in "Finding a free port…", with no terminal yet.
    assert_eq!(
        app.read_with(cx, |a, _| a.phase().clone()),
        WebAppPhase::AllocatingPort
    );
    assert_eq!(server_terminal(cx, &workspace, &tab), "starting");
    for _ in 0..1000 {
        cx.run_until_parked();
        let phase = app.read_with(cx, |a, _| a.phase().clone());
        if phase != WebAppPhase::AllocatingPort {
            // The server is waited for once its terminal is there.
            assert_eq!(phase, WebAppPhase::WaitingForServer { port: 1 });
            assert_eq!(server_terminal(cx, &workspace, &tab), "attached");
            let state = workspace.read_with(cx, |w, _| w.file().app_states[&tab].state.clone());
            assert!(
                state["ptyId"].as_str().is_some_and(|id| !id.is_empty()),
                "{state}"
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the server's terminal never started");
}

#[gpui_kit::test]
fn a_reopened_web_app_and_its_retry_go_on_with_the_server_terminal_already_running(
    cx: &mut TestAppContext,
) {
    use treeterm_core::pty::CreatePty;
    use treeterm_model::web_app::WebAppPhase;
    cx.executor().allow_parking();
    let h = harness();
    let (_session, workspace) = web_app_workspace(cx, &h, h.conn.clone(), "sleep 300");
    // The server an earlier run of the app started, still running (a reopened session).
    let handle = "web-app-server";
    let pty_id = futures::executor::block_on(h.conn.create_pty(CreatePty {
        cwd: h.daemon.root().to_string_lossy().into_owned(),
        startup_command: Some("sleep 300".to_owned()),
        handle: Some(handle.to_owned()),
        ..CreatePty::default()
    }))
    .unwrap()
    .unwrap();
    let state = serde_json::json!({
        "port": { "status": "assigned", "port": 1 }, "ptyId": pty_id, "ptyHandle": handle
    });
    let tab = workspace
        .update(cx, |w, cx| w.add_tab_with("webapp-py", state, cx))
        .unwrap();
    let Some(TabContent::WebApp { app, .. }) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a web app tab");
    };
    let (requests, _requests) = server_terminal_requests(cx, &workspace, &tab, &app);
    let phase = |cx: &mut TestAppContext| app.read_with(cx, |a, _| a.phase().clone());
    // Its terminal shows at once; the start-up still begins in "Finding a free port…".
    let terminal = attached_server_terminal(cx, &workspace, &tab);
    assert_eq!(phase(cx), WebAppPhase::AllocatingPort);

    // The start-up asks for the terminal and is answered at once with the one attached.
    wait_until(cx, &app, |a| {
        *a.phase() == WebAppPhase::WaitingForServer { port: 1 }
    });
    assert_eq!(*requests.borrow(), ["attached"]);
    assert_eq!(
        attached_server_terminal(cx, &workspace, &tab).entity_id(),
        terminal.entity_id()
    );
    assert_eq!(pty_ids(&h), [pty_id.as_str()]);

    // Retry (and Restart on the Port Forward sub-tab) runs the start-up again, with it too.
    app.update(cx, |a, cx| a.retry(cx));
    assert_eq!(phase(cx), WebAppPhase::AllocatingPort);
    wait_until(cx, &app, |a| {
        *a.phase() == WebAppPhase::WaitingForServer { port: 1 }
    });
    assert_eq!(*requests.borrow(), ["attached", "attached"]);
    assert_eq!(
        attached_server_terminal(cx, &workspace, &tab).entity_id(),
        terminal.entity_id()
    );
    let state = workspace.read_with(cx, |w, _| w.file().app_states[&tab].state.clone());
    assert_eq!(state["ptyId"], pty_id.as_str());
    assert_eq!(pty_ids(&h), [pty_id]);
}

#[gpui_kit::test]
fn a_web_app_whose_server_terminal_fails_shows_the_error_and_retry_asks_for_it_again(
    cx: &mut TestAppContext,
) {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use treeterm_model::web_app::{WebAppEvent, WebAppModel, WebAppPhase};
    cx.executor().allow_parking();
    let h = harness();
    let exec = h.conn.exec_client();
    let app = cx.new(|cx| WebAppModel::new(exec, "tab-1".to_owned(), Some(1), None, None, cx));
    let needed = Rc::new(RefCell::new(Vec::new()));
    let seen = needed.clone();
    let _events = cx.update(|cx| {
        cx.subscribe(&app, move |_, event: &WebAppEvent, _| match event {
            WebAppEvent::ServerPtyNeeded(port) => seen.borrow_mut().push(*port),
            WebAppEvent::PortAssigned(_) | WebAppEvent::LocalPortAssigned(_) => {}
        })
    });
    let notified = Rc::new(Cell::new(0));
    let count = notified.clone();
    let _redraws = cx.update(|cx| cx.observe(&app, move |_, _| count.set(count.get() + 1)));
    let phase = |cx: &mut TestAppContext| app.read_with(cx, |a, _| a.phase().clone());

    cx.run_until_parked();
    assert_eq!(*needed.borrow(), [1]);
    assert_eq!(phase(cx), WebAppPhase::AllocatingPort);
    app.update(cx, |a, _| a.server_pty_settled(Err("boom".to_owned())));
    cx.run_until_parked();
    assert_eq!(phase(cx), WebAppPhase::Error("boom".to_owned()));

    // Retry shows "Finding a free port…" at once and asks for the terminal again.
    let before = notified.get();
    app.update(cx, |a, cx| a.retry(cx));
    assert_eq!(phase(cx), WebAppPhase::AllocatingPort);
    assert!(notified.get() > before, "Retry redraws");
    cx.run_until_parked();
    assert_eq!(*needed.borrow(), [1, 1]);
    app.update(cx, |a, _| a.server_pty_settled(Ok(())));
    cx.run_until_parked();
    assert_eq!(phase(cx), WebAppPhase::WaitingForServer { port: 1 });
    // An answer nobody waits for any more is dropped.
    app.update(cx, |a, _| a.server_pty_settled(Err("late".to_owned())));
    assert_eq!(phase(cx), WebAppPhase::WaitingForServer { port: 1 });
}

#[gpui_kit::test]
fn retry_starts_a_web_apps_server_terminal_again_after_it_failed_to_start(cx: &mut TestAppContext) {
    use treeterm_model::web_app::WebAppPhase;
    cx.executor().allow_parking();
    let h = harness();
    let dir = tempfile::Builder::new()
        .prefix("tt")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = dir.path().join("p.sock");
    let proxy = Proxy::start(&socket, h.daemon.socket_path());
    let conn = futures::executor::block_on(DaemonConnection::open(&h.rt, &socket))
        .unwrap()
        .unwrap();
    let (_session, workspace) = web_app_workspace(cx, &h, conn.clone(), "echo serving on $PORT");

    // The daemon cannot be reached: the server's PTY fails to start.
    drop(proxy);
    for _ in 0..500 {
        if futures::executor::block_on(conn.list_pty_sessions())
            .unwrap()
            .is_err()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let (tab, app) = web_app_on_port_1(cx, &workspace);
    wait_until(cx, &app, |a| matches!(a.phase(), WebAppPhase::Error(_)));
    let WebAppPhase::Error(error) = app.read_with(cx, |a, _| a.phase().clone()) else {
        unreachable!()
    };
    assert!(!error.is_empty());
    assert_eq!(
        server_terminal(cx, &workspace, &tab),
        format!("failed: Failed to start terminal: {error}")
    );

    // Retry starts it again (it fails again: the connection stays down), rather than
    // waiting for the failed one.
    app.update(cx, |a, cx| a.retry(cx));
    assert_eq!(
        app.read_with(cx, |a, _| a.phase().clone()),
        WebAppPhase::AllocatingPort
    );
    wait_until(cx, &app, |a| {
        !matches!(a.phase(), WebAppPhase::AllocatingPort)
    });
    assert_eq!(
        app.read_with(cx, |a, _| a.phase().clone()),
        WebAppPhase::Error(error.clone())
    );
    assert_eq!(
        server_terminal(cx, &workspace, &tab),
        format!("failed: Failed to start terminal: {error}")
    );
}

#[gpui_kit::test]
fn retry_while_a_web_apps_server_terminal_is_being_created_waits_for_that_terminal(
    cx: &mut TestAppContext,
) {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use treeterm_model::web_app::{WebAppEvent, WebAppPhase};
    cx.executor().allow_parking();
    let h = harness();
    let (_session, workspace) = web_app_workspace(cx, &h, h.conn.clone(), "sleep 300");
    let (tab, app) = web_app_on_port_1(cx, &workspace);
    let (requests, _requests) = server_terminal_requests(cx, &workspace, &tab, &app);
    // Retried once the store is creating the terminal (its handler runs first), from a task
    // of its own as a click is, not from within the start-up it replaces.
    let retried = Rc::new(Cell::new(false));
    let (once, retrying) = (retried.clone(), app.downgrade());
    let _retry = cx.update(|cx| {
        cx.subscribe(&app, move |_, event: &WebAppEvent, cx| match event {
            WebAppEvent::ServerPtyNeeded(_) if !once.replace(true) => {
                let app = retrying.clone();
                cx.spawn(async move |cx| {
                    app.update(cx, |a, cx| a.retry(cx))
                        .expect("the web app is open")
                })
                .detach();
            }
            WebAppEvent::ServerPtyNeeded(_)
            | WebAppEvent::PortAssigned(_)
            | WebAppEvent::LocalPortAssigned(_) => {}
        })
    });
    // The server goes on in the terminal it was creating; it is waited for only once that
    // terminal is attached.
    let shell_when_waiting = Rc::new(RefCell::new(None));
    let (seen, reading, owned_tab) = (shell_when_waiting.clone(), workspace.clone(), tab.clone());
    let _waiting = cx.update(|cx| {
        cx.observe(&app, move |app, cx| {
            if *app.read(cx).phase() == (WebAppPhase::WaitingForServer { port: 1 })
                && seen.borrow().is_none()
            {
                *seen.borrow_mut() = Some(shell_shows(reading.read(cx).tab_content(&owned_tab)));
            }
        })
    });

    wait_until(cx, &app, |a| {
        *a.phase() == WebAppPhase::WaitingForServer { port: 1 }
    });
    assert!(retried.get());
    // The second start-up found the terminal still being created.
    assert_eq!(*requests.borrow(), ["starting", "starting"]);
    assert_eq!(shell_when_waiting.borrow().as_deref(), Some("attached"));
    let state = workspace.read_with(cx, |w, _| w.file().app_states[&tab].state.clone());
    let pty_id = state["ptyId"]
        .as_str()
        .expect("the terminal's id is kept")
        .to_owned();
    assert_eq!(pty_ids(&h), [pty_id]);
}

#[gpui_kit::test]
fn a_web_app_closed_while_its_server_terminal_starts_kills_it_once_it_exists(
    cx: &mut TestAppContext,
) {
    use treeterm_model::web_app::WebAppEvent;
    cx.executor().allow_parking();
    let h = harness();
    let (_session, workspace) = web_app_workspace(cx, &h, h.conn.clone(), "echo serving on $PORT");
    let (tab, app) = web_app_on_port_1(cx, &workspace);
    // Closed as soon as its creation is under way.
    let (closing, owned_tab) = (workspace.clone(), tab.clone());
    let _close = cx.update(|cx| {
        cx.subscribe(&app, move |_, event: &WebAppEvent, cx| match event {
            WebAppEvent::ServerPtyNeeded(_) => {
                closing.update(cx, |w, cx| w.remove_tab(&owned_tab, cx))
            }
            WebAppEvent::PortAssigned(_) | WebAppEvent::LocalPortAssigned(_) => {}
        })
    });
    drop(app);
    cx.run_until_parked();
    assert_eq!(server_terminal(cx, &workspace, &tab), "gone");
    closed_tabs_ptys_start_then_are_killed(cx, &h, 1);
}

#[gpui_kit::test]
fn disposing_the_session_stops_a_web_app_starting_up(cx: &mut TestAppContext) {
    use treeterm_model::web_app::{WebAppModel, WebAppPhase};
    cx.executor().allow_parking();
    let h = harness();
    let (session, workspace) = web_app_workspace(cx, &h, h.conn.clone(), "sleep 300");
    // Opened, and looking for a free port, when the window's connection is replaced
    // (`handleReconnected`), say. The page (a view) still holds it.
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("webapp-py", cx))
        .unwrap();
    let Some(TabContent::WebApp { app, .. }) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a web app tab");
    };
    session.update(cx, |s, cx| s.dispose(cx));
    // Its Retry starts nothing either.
    app.update(cx, |a, cx| a.retry(cx));

    // By the time a start-up still going has found its free port, and a while after.
    let exec = h.conn.exec_client();
    let live = cx.new(|cx| WebAppModel::new(exec, "live".to_owned(), None, None, None, cx));
    wait_until(cx, &live, |a| a.port().is_some());
    for _ in 0..30 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        app.read_with(cx, |a, _| (a.phase().clone(), a.port())),
        (WebAppPhase::AllocatingPort, None)
    );
    let state = workspace.read_with(cx, |w, _| w.file().app_states[&tab].state.clone());
    assert_eq!(state["port"], serde_json::json!({ "status": "unassigned" }));
    assert!(pty_ids(&h).is_empty(), "no server was started");
}

#[gpui_kit::test]
fn a_disposed_session_starts_no_web_app_when_settings_change(cx: &mut TestAppContext) {
    use treeterm_model::web_app::{WebAppModel, WebAppPhase};
    cx.executor().allow_parking();
    let h = harness();
    let (session, workspace, settings) = web_app_session(cx, &h, h.conn.clone(), "sleep 300");
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("webapp-py", cx))
        .unwrap();
    let Some(TabContent::WebApp { app, .. }) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a web app tab");
    };
    // Disposed while the page (a view) still holds it, and then the settings change.
    session.update(cx, |s, cx| s.dispose(cx));
    settings.update(cx, |s, cx| s.update(|s| s.terminal.font_size = 17.0, cx));
    assert_eq!(
        settings.read_with(cx, |s, _| s.settings().terminal.font_size),
        17.0
    );

    // By the time a start-up begun then would have found its free port, and a while after.
    let exec = h.conn.exec_client();
    let live = cx.new(|cx| WebAppModel::new(exec, "live".to_owned(), None, None, None, cx));
    wait_until(cx, &live, |a| a.port().is_some());
    for _ in 0..30 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // No Web App started again: the tab shows none, or the disposed one.
    if let Some(TabContent::WebApp { app: shown, .. }) =
        workspace.read_with(cx, |w, _| w.tab_content(&tab))
    {
        assert_eq!(shown, app, "a new Web App started");
    }
    assert_eq!(
        app.read_with(cx, |a, _| (a.phase().clone(), a.port())),
        (WebAppPhase::AllocatingPort, None)
    );
    let state = workspace.read_with(cx, |w, _| w.file().app_states[&tab].state.clone());
    assert_eq!(state["port"], serde_json::json!({ "status": "unassigned" }));
    assert!(pty_ids(&h).is_empty(), "no server was started");
}

#[gpui_kit::test]
fn a_local_browser_tab_opens_its_remembered_page_directly(cx: &mut TestAppContext) {
    use treeterm_model::browser_page::BrowserPhase;
    use treeterm_model::workspace_store::PageHost;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "browser": { "instances": [{ "id": "docs", "name": "Docs", "icon": "B", "url": "http://localhost:3000/", "isDefault": false }] }
    }))
    .unwrap();
    let conn = h.conn.clone();
    let settings_store = cx.new(|_| SettingsStore::in_memory(settings));
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings_store,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| {
            w.add_tab_with(
                "browser-docs",
                serde_json::json!({ "path": "/guide?x=1" }),
                cx,
            )
        })
        .unwrap();
    let Some(TabContent::Browser { page, forward }) =
        workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a browser tab");
    };
    // No forward on this machine: the page is ready at once, on the page the tab remembers.
    assert!(matches!(forward, PageHost::Local));
    let ready = BrowserPhase::Ready {
        home: "http://localhost:3000/".into(),
    };
    assert_eq!(
        page.read_with(cx, |p, _| (p.phase().clone(), p.page_mount())),
        (ready.clone(), 1)
    );
    let page_url = |cx: &mut TestAppContext| {
        workspace.read_with(cx, |w, _| w.page_url(&tab, "http://localhost:3000/"))
    };
    assert_eq!(
        page_url(cx),
        Ok("http://localhost:3000/guide?x=1".to_owned())
    );
    // Ready again keeps the page open where it is.
    page.update(cx, |p, cx| p.restart_forward(cx));
    page.update(cx, |p, cx| p.retry(cx));
    assert_eq!(
        page.read_with(cx, |p, _| (p.phase().clone(), p.page_mount())),
        (ready, 1)
    );
    workspace.update(cx, |w, cx| w.remove_tab(&tab, cx));
    assert!(
        workspace
            .read_with(cx, |w, _| w.tab_content(&tab))
            .is_none()
    );
}

/// A new tab of a Browser instance opening `url`, on a loaded local workspace: its
/// workspace, its id and its page.
fn local_browser_page(
    cx: &mut TestAppContext,
    url: &str,
) -> (
    Harness,
    Entity<SessionStore>,
    Entity<WorkspaceStore>,
    String,
    Entity<treeterm_model::browser_page::BrowserPageModel>,
) {
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let settings = treeterm_core::settings::from_value(serde_json::json!({
        "browser": { "instances": [{ "id": "docs", "name": "Docs", "icon": "B", "url": url, "isDefault": false }] }
    }))
    .unwrap();
    let (conn, settings) = (
        h.conn.clone(),
        cx.new(|_| SettingsStore::in_memory(settings)),
    );
    let store = cx.new(|cx| {
        SessionStore::new(
            conn,
            "client-a".into(),
            settings,
            None,
            cx.new(ConnectionTraffic::new),
            cx,
        )
    });
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("browser-docs", cx))
        .unwrap();
    let Some(TabContent::Browser { page, .. }) =
        workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a browser tab");
    };
    (h, store, workspace, tab, page)
}

#[gpui_kit::test]
fn a_browser_start_page_off_localhost_is_an_error_with_retry_on_this_machine_too(
    cx: &mut TestAppContext,
) {
    use treeterm_model::browser_page::BrowserPhase;
    cx.executor().allow_parking();
    let (_h, _store, _workspace, _tab, page) = local_browser_page(cx, "ftp://localhost/");
    let error = BrowserPhase::Error(
        "URL must be http(s)://localhost or 127.0.0.1: ftp://localhost/".into(),
    );
    assert_eq!(page.read_with(cx, |p, _| p.phase().clone()), error);
    page.update(cx, |p, cx| p.retry(cx));
    // No page is ever opened.
    assert_eq!(
        page.read_with(cx, |p, _| (p.phase().clone(), p.page_mount())),
        (error, 0)
    );
}

#[gpui_kit::test]
fn a_browser_start_page_opens_as_whatwg_url_reads_it(cx: &mut TestAppContext) {
    use treeterm_model::browser_page::BrowserPhase;
    cx.executor().allow_parking();
    let (_h, _store, workspace, tab, page) =
        local_browser_page(cx, " HTTP://LOCALHOST:3000/grafana ");
    let home = "http://localhost:3000/grafana";
    assert_eq!(
        page.read_with(cx, |p, _| p.phase().clone()),
        BrowserPhase::Ready { home: home.into() }
    );
    assert_eq!(
        workspace.read_with(cx, |w, _| w.page_url(&tab, home)),
        Ok(home.to_owned())
    );
}

#[gpui_kit::test]
fn a_browser_start_page_with_a_path_reopens_on_the_page_remembered_from_it(
    cx: &mut TestAppContext,
) {
    use treeterm_model::browser_page::BrowserPhase;
    cx.executor().allow_parking();
    let (h, _store, workspace, tab, page) = local_browser_page(cx, "http://localhost:3000/app/");
    let home = "http://localhost:3000/app/";
    assert_eq!(
        page.read_with(cx, |p, _| p.phase().clone()),
        BrowserPhase::Ready { home: home.into() }
    );
    let page_url = |cx: &mut TestAppContext| workspace.read_with(cx, |w, _| w.page_url(&tab, home));
    let remember = |cx: &mut TestAppContext, url: &str| {
        workspace.update(cx, |w, cx| w.remember_page(&tab, home, url, cx))
    };
    assert_eq!(page_url(cx), Ok(home.to_owned()));
    // The start page itself is remembered by its path, which reopens it (not `/app/app/`).
    remember(cx, home);
    assert_eq!(page_url(cx), Ok(home.to_owned()));
    remember(cx, "http://localhost:3000/app/x?y#z");
    wait_for_disk(cx, || {
        file_on_disk(&h, "a")["appStates"][&tab]["state"]["path"] == "/app/x?y#z"
    });
    assert_eq!(
        page_url(cx),
        Ok("http://localhost:3000/app/x?y#z".to_owned())
    );
    // Another origin is not remembered.
    remember(cx, "http://localhost:4000/");
    assert_eq!(
        page_url(cx),
        Ok("http://localhost:3000/app/x?y#z".to_owned())
    );
    // A path whose page cannot be read is an error, not a blank page.
    workspace.update(cx, |w, cx| {
        w.update_tab_state(&tab, |state| state["path"] = "http://[".into(), cx)
    });
    assert!(page_url(cx).is_err_and(|error| error.starts_with("Invalid page path http://[: ")));
}

#[gpui_kit::test]
fn auto_open_adopts_worktrees_under_their_detected_parents(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AutoOpenItem;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let feat = h.daemon.root().join("wt-feat");
    let sub = h.daemon.root().join("wt-sub");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "feat",
        feat.to_str().unwrap(),
    ]);
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "sub",
        sub.to_str().unwrap(),
        "feat",
    ]);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let items = vec![
        // Child first: it must still be created after its parent.
        AutoOpenItem {
            path: path(&sub),
            branch: "sub".into(),
            parent_path: Some(path(&feat)),
            display_name: Some("Sub work".into()),
            description: None,
        },
        AutoOpenItem {
            path: path(&feat),
            branch: "feat".into(),
            parent_path: None,
            display_name: None,
            description: Some("the feature".into()),
        },
    ];
    let opened = store.update(cx, |s, cx| s.auto_open_worktrees(&root, items, cx));
    // Resolves once every child is open.
    assert_eq!(recv(cx, opened), Ok(()));
    let find = |s: &SessionStore, p: &str, cx: &gpui_kit::App| {
        s.workspace_ids()
            .find(|id| {
                s.workspace_store(id)
                    .is_some_and(|w| w.read(cx).workspace().path == p)
            })
            .cloned()
    };
    let entries = cx.read(|cx| {
        let s = store.read(cx);
        s.workspace_ids()
            .map(|id| match s.entry(id) {
                Some(WorkspaceEntry::Loaded(w)) => format!("{id}: {}", w.read(cx).workspace().path),
                Some(WorkspaceEntry::Error { error, .. }) => format!("{id}: error {error}"),
                Some(WorkspaceEntry::Loading { message, .. }) => format!("{id}: loading {message}"),
                Some(WorkspaceEntry::OperationError { error, .. }) => {
                    format!("{id}: op error {error}")
                }
                None => format!("{id}: none"),
            })
            .collect::<Vec<_>>()
    });
    assert!(
        entries.len() == 3,
        "{entries:#?} want {} and {}",
        path(&feat),
        path(&sub)
    );
    let (feat_id, sub_id) = cx.read(|cx| {
        let s = store.read(cx);
        (
            find(s, &path(&feat), cx).unwrap(),
            find(s, &path(&sub), cx).unwrap(),
        )
    });
    let (feat_file, sub_file) = (file_of(cx, &store, &feat_id), file_of(cx, &store, &sub_id));
    assert_eq!(feat_file.parent_id.as_deref(), Some(root.as_str()));
    assert_eq!(
        feat_file.metadata.get("description").map(String::as_str),
        Some("the feature")
    );
    // Named after the remembered display name, else the branch (not the directory).
    assert_eq!(feat_file.name, "feat");
    assert_eq!(sub_file.name, "Sub work");
    assert_eq!(sub_file.parent_id.as_deref(), Some(feat_id.as_str()));
    assert_eq!(sub_file.display_name(), "Sub work");
    assert_eq!(
        sub_file
            .metadata
            .get("branchIsUserDefined")
            .map(String::as_str),
        Some("true")
    );
}

/// Auto Open walks the rows from the last, as Electron does: rows A, B, C under the root are
/// created C, B, A, so the tree lists them in that order and A, created last, is shown.
#[gpui_kit::test]
fn auto_open_shows_the_first_row_created_last(cx: &mut TestAppContext) {
    use treeterm_model::session_store::AutoOpenItem;
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
    let branches = ["a", "b", "c"];
    let paths: Vec<String> = branches
        .iter()
        .map(|branch| {
            let worktree = h.daemon.root().join(format!("wt-{branch}"));
            repo.git(&[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                worktree.to_str().unwrap(),
            ]);
            path(&worktree)
        })
        .collect();
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let items = branches
        .iter()
        .zip(&paths)
        .map(|(branch, path)| AutoOpenItem {
            path: path.clone(),
            branch: (*branch).to_owned(),
            parent_path: None,
            display_name: None,
            description: None,
        })
        .collect();
    let opened = store.update(cx, |s, cx| s.auto_open_worktrees(&root, items, cx));
    assert_eq!(recv(cx, opened), Ok(()));
    let (rows, active) = cx.read(|cx| {
        let s = store.read(cx);
        let path_of = |id: &str| {
            s.workspace_store(id)
                .map(|w| w.read(cx).workspace().path.clone())
        };
        let rows: Vec<Option<String>> = s
            .tree_rows(&HashSet::new(), cx)
            .iter()
            .map(|row| path_of(&row.id))
            .collect();
        (rows, s.active_workspace().and_then(path_of))
    });
    let tree = [
        path(&repo.path),
        paths[2].clone(),
        paths[1].clone(),
        paths[0].clone(),
    ];
    assert_eq!(rows, tree.map(Some).to_vec());
    assert_eq!(active, Some(paths[0].clone()));
}

#[gpui_kit::test]
fn a_lock_held_elsewhere_shows_and_can_be_forced_open(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| matches!(s.state(), SessionState::Live));
    // Another connection takes the lock and never releases it.
    let other = futures::executor::block_on(treeterm_core::daemon::DaemonConnection::open(
        &h.rt,
        h.daemon.socket_path(),
    ))
    .unwrap()
    .unwrap();
    let locked =
        futures::executor::block_on(other.lock_session(std::time::Duration::from_secs(600)))
            .unwrap()
            .unwrap();
    assert!(matches!(
        locked,
        treeterm_core::daemon::SessionLockResult::Acquired(_)
    ));
    wait_until(cx, &store, |s| s.is_locked());
    store.update(cx, |s, cx| s.force_unlock(cx));
    wait_until(cx, &store, |s| !s.is_locked());
}

/// Every `WorkspaceRemoved` the store emits, in order.
fn record_removals(
    cx: &mut TestAppContext,
    store: &Entity<SessionStore>,
) -> std::rc::Rc<std::cell::RefCell<Vec<String>>> {
    let removed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = removed.clone();
    cx.update(|cx| {
        cx.subscribe(store, move |_, event: &SessionEvent, _| {
            if let SessionEvent::WorkspaceRemoved(id) = event {
                sink.borrow_mut().push(id.clone());
            }
        })
        .detach()
    });
    removed
}

#[gpui_kit::test]
fn a_loading_or_failed_child_is_dismissed_at_once_and_no_longer_shown(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let removed = record_removals(cx, &store);
    let root = open_repo_workspace(cx, &store, &repo);
    // Another window holds the lock: a new child fails before git runs.
    let other = futures::executor::block_on(treeterm_core::daemon::DaemonConnection::open(
        &h.rt,
        h.daemon.socket_path(),
    ))
    .unwrap()
    .unwrap();
    let locked =
        futures::executor::block_on(other.lock_session(std::time::Duration::from_secs(600)))
            .unwrap()
            .unwrap();
    assert!(matches!(
        locked,
        treeterm_core::daemon::SessionLockResult::Acquired(_)
    ));

    // A row still waiting for the lock goes. It was active from its placeholder on, so
    // none is now (`activeWorkspaceId` cleared).
    let pending = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feature-x".into(), false, None, cx)
        })
        .unwrap();
    assert!(store.read_with(cx, |s, _| {
        matches!(s.entry(&pending), Some(WorkspaceEntry::Loading { name, .. }) if name == "feature-x")
    }));
    assert_eq!(
        store.read_with(cx, |s, _| s.active_workspace().map(str::to_owned)),
        Some(pending.clone())
    );
    store.update(cx, |s, cx| s.dismiss_workspace(&pending, cx));
    store.read_with(cx, |s, _| {
        assert!(s.entry(&pending).is_none());
        assert_eq!(s.active_workspace(), None);
    });
    assert_eq!(*removed.borrow(), vec![pending.clone()]);

    // A failed row goes, and is no longer shown. (Its lock is asked for after the first's.)
    let failed = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feature-y".into(), false, None, cx)
        })
        .unwrap();
    wait_until(cx, &store, |s| {
        matches!(s.entry(&failed), Some(WorkspaceEntry::Error { .. }))
    });
    store.read_with(cx, |s, _| match s.entry(&failed) {
        Some(WorkspaceEntry::Error { name, error }) => {
            assert_eq!(name, "feature-y");
            assert_eq!(error, "Session is locked by another window");
        }
        _ => unreachable!(),
    });
    store.update(cx, |s, cx| s.set_active_workspace(root.clone(), cx));
    store.update(cx, |s, cx| s.dismiss_workspace(&failed, cx));
    store.read_with(cx, |s, _| {
        assert!(s.entry(&failed).is_none());
        // Another workspace stays active.
        assert_eq!(s.active_workspace(), Some(root.as_str()));
    });
    assert_eq!(*removed.borrow(), vec![pending, failed]);

    // A loaded workspace is not dismissed.
    store.update(cx, |s, cx| s.dismiss_workspace(&root, cx));
    store.read_with(cx, |s, _| {
        assert!(loaded(s, &root));
        assert_eq!(s.active_workspace(), Some(root.as_str()));
    });
    assert_eq!(removed.borrow().len(), 2);
}

#[gpui_kit::test]
fn a_dismissed_workspace_comes_back_once_its_file_is_valid(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    let path = h.daemon.workspaces_dir().join("broken.json");
    std::fs::write(&path, "{").unwrap();
    publish(&h, &["broken"]);
    let store = open_store(cx, &h, "client-a");
    let removed = record_removals(cx, &store);
    wait_until(cx, &store, |s| {
        matches!(s.entry("broken"), Some(WorkspaceEntry::Error { .. }))
    });

    store.update(cx, |s, cx| s.dismiss_workspace("broken", cx));
    assert!(store.read_with(cx, |s, _| s.entry("broken").is_none()));
    assert_eq!(*removed.borrow(), vec!["broken".to_owned()]);

    // Still in the session: its file is still watched.
    std::fs::write(&path, body("fixed", None)).unwrap();
    wait_until(cx, &store, |s| loaded(s, "broken"));
    assert_eq!(
        store.read_with(cx, |s, cx| ws(s, "broken").read(cx).file().name.clone()),
        "fixed"
    );
}

/// `createChildWithLoading` sets the entry when its lock wait or git operation ends, also
/// when it was dismissed meanwhile: the child comes back, failed or created, without
/// becoming active again.
#[gpui_kit::test]
fn a_child_dismissed_while_it_waits_or_git_runs_comes_back(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);

    // Refused the lock: back as the failure.
    let other = futures::executor::block_on(treeterm_core::daemon::DaemonConnection::open(
        &h.rt,
        h.daemon.socket_path(),
    ))
    .unwrap()
    .unwrap();
    let locked =
        futures::executor::block_on(other.lock_session(std::time::Duration::from_secs(600)))
            .unwrap()
            .unwrap();
    assert!(matches!(
        locked,
        treeterm_core::daemon::SessionLockResult::Acquired(_)
    ));
    let refused = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feature-x".into(), false, None, cx)
        })
        .unwrap();
    store.update(cx, |s, cx| s.dismiss_workspace(&refused, cx));
    assert!(store.read_with(cx, |s, _| s.entry(&refused).is_none()));
    wait_until(cx, &store, |s| {
        matches!(s.entry(&refused), Some(WorkspaceEntry::Error { .. }))
    });
    store.read_with(cx, |s, _| {
        match s.entry(&refused) {
            Some(WorkspaceEntry::Error { name, error }) => {
                assert_eq!(name, "feature-x");
                assert_eq!(error, "Session is locked by another window");
            }
            _ => unreachable!(),
        }
        assert_eq!(s.active_workspace(), None);
    });
    futures::executor::block_on(other.unlock_session())
        .unwrap()
        .unwrap();

    // Dismissed while git creates it: back as the workspace, its worktree tracked.
    let created = store
        .update(cx, |s, cx| {
            s.add_child_workspace(&root, "feature-y".into(), false, None, cx)
        })
        .unwrap();
    store.update(cx, |s, cx| s.dismiss_workspace(&created, cx));
    assert!(store.read_with(cx, |s, _| s.entry(&created).is_none()));
    wait_child(cx, &store, &created);
    assert_eq!(
        store.read_with(cx, |s, _| s.active_workspace().map(str::to_owned)),
        None
    );
    assert!(repo.worktrees_home.join("feature-y").exists());
    wait_for_disk(cx, || {
        h.daemon
            .workspaces_dir()
            .join(format!("{created}.json"))
            .exists()
    });
    assert_eq!(file_on_disk(&h, &created)["parentId"], root.as_str());
}

/// How a workspace's entry stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Loaded,
    OperationError,
    Gone,
}

fn standing(s: &SessionStore, id: &str) -> Standing {
    match s.entry(id) {
        Some(WorkspaceEntry::Loaded(_)) => Standing::Loaded,
        Some(WorkspaceEntry::OperationError { .. }) => Standing::OperationError,
        None => Standing::Gone,
        Some(WorkspaceEntry::Loading { .. } | WorkspaceEntry::Error { .. }) => {
            panic!("{id} is not loaded")
        }
    }
}

/// A removal refused the lock shows that on the workspace. Cancel (`clearWorkspaceError`)
/// brings the same workspace back; a removal that takes the lock first clears an earlier
/// error (`removeWorkspaceWithLoading`).
#[gpui_kit::test]
fn an_operation_error_goes_on_cancel_and_once_a_removal_holds_the_lock(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(
        h.daemon.workspaces_dir().join("root.json"),
        body("root", None),
    )
    .unwrap();
    publish(&h, &["root"]);
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "root"));
    let workspace = store.read_with(cx, |s, _| ws(s, "root"));
    let other = futures::executor::block_on(treeterm_core::daemon::DaemonConnection::open(
        &h.rt,
        h.daemon.socket_path(),
    ))
    .unwrap()
    .unwrap();
    let locked =
        futures::executor::block_on(other.lock_session(std::time::Duration::from_secs(600)))
            .unwrap()
            .unwrap();
    assert!(matches!(
        locked,
        treeterm_core::daemon::SessionLockResult::Acquired(_)
    ));
    let refused = |cx: &mut TestAppContext| {
        store.update(cx, |s, cx| {
            s.remove_workspace("root", RemoveMode::KeepWorktreeAndBranch, cx)
        });
        wait_until(
            cx,
            &store,
            |s| matches!(s.entry("root"), Some(WorkspaceEntry::OperationError { error, .. }) if error == "Session is locked by another window"),
        );
    };

    refused(cx);
    store.update(cx, |s, cx| s.clear_workspace_error("root", cx));
    store.read_with(cx, |s, _| match s.entry("root") {
        Some(WorkspaceEntry::Loaded(store)) => assert_eq!(store.entity_id(), workspace.entity_id()),
        _ => panic!("not loaded again"),
    });

    refused(cx);
    let seen = std::rc::Rc::new(std::cell::RefCell::new(vec![Standing::OperationError]));
    let sink = seen.clone();
    cx.update(|cx| {
        cx.observe(&store, move |store, cx| {
            let now = standing(store.read(cx), "root");
            let mut seen = sink.borrow_mut();
            if seen.last() != Some(&now) {
                seen.push(now);
            }
        })
        .detach()
    });
    futures::executor::block_on(other.unlock_session())
        .unwrap()
        .unwrap();
    store.update(cx, |s, cx| {
        s.remove_workspace("root", RemoveMode::KeepWorktreeAndBranch, cx)
    });
    wait_until(cx, &store, |s| s.entry("root").is_none());
    assert_eq!(
        *seen.borrow(),
        vec![Standing::OperationError, Standing::Loaded, Standing::Gone]
    );
}

#[gpui_kit::test]
fn a_file_downloads_to_a_local_path(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let source = h.daemon.root().join("data.bin");
    std::fs::write(&source, [0u8, 1, 2, 255, 7]).unwrap();
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("filesystem", cx))
        .unwrap();
    let Some(TabContent::Files(files)) = workspace.read_with(cx, |w, _| w.tab_content(&tab)) else {
        panic!("not a files tab");
    };
    let out = tempfile::tempdir().unwrap();
    let destination = out.path().join("copy.bin");
    files.update(cx, |f, cx| {
        f.download(
            &source.to_string_lossy(),
            destination.clone(),
            f.reads(),
            cx,
        )
    });
    wait_until(cx, &files, |f| {
        *f.download_state() == treeterm_model::file_browser::DownloadState::Idle
            && destination.exists()
    });
    assert_eq!(
        std::fs::read(&destination).unwrap(),
        vec![0u8, 1, 2, 255, 7]
    );
}

#[gpui_kit::test]
fn a_download_belongs_to_the_file_it_was_started_on(cx: &mut TestAppContext) {
    use treeterm_model::file_browser::DownloadState;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let (a, b) = (h.daemon.root().join("a.bin"), h.daemon.root().join("b.bin"));
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();
    let (a, b) = (
        a.to_string_lossy().into_owned(),
        b.to_string_lossy().into_owned(),
    );
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("filesystem", cx))
        .unwrap();
    let Some(TabContent::Files(files)) = workspace.read_with(cx, |w, _| w.tab_content(&tab)) else {
        panic!("not a files tab");
    };
    let out = tempfile::tempdir().unwrap();
    let state = |cx: &mut TestAppContext| files.read_with(cx, |f, _| f.download_state().clone());

    // A failure shows on its file only: the next file's button starts at Idle.
    files.update(cx, |f, cx| f.select_file(&a, cx));
    files.update(cx, |f, cx| {
        f.download(&a, out.path().join("missing/a.bin"), f.reads(), cx)
    });
    wait_until(cx, &files, |f| {
        matches!(f.download_state(), DownloadState::Failed(_))
    });
    files.update(cx, |f, cx| f.select_file(&b, cx));
    assert_eq!(state(cx), DownloadState::Idle);

    // So does a running download, which keeps going while the next file downloads; the
    // newer file's failure is the one shown.
    let b_copy = out.path().join("b.bin");
    files.update(cx, |f, cx| f.download(&b, b_copy.clone(), f.reads(), cx));
    assert_eq!(state(cx), DownloadState::Downloading);
    files.update(cx, |f, cx| f.select_file(&a, cx));
    assert_eq!(state(cx), DownloadState::Idle);
    files.update(cx, |f, cx| {
        f.download(&a, out.path().join("missing/a.bin"), f.reads(), cx)
    });
    wait_until(cx, &files, |f| {
        matches!(f.download_state(), DownloadState::Failed(_)) && b_copy.exists()
    });
    cx.run_until_parked();
    assert!(matches!(state(cx), DownloadState::Failed(error) if error.contains("missing/a.bin")));
    assert_eq!(std::fs::read(&b_copy).unwrap(), b"b");

    // Picking the file shown keeps its state.
    files.update(cx, |f, cx| f.select_file(&a, cx));
    assert!(matches!(state(cx), DownloadState::Failed(_)));
}

#[gpui_kit::test]
fn a_download_confirmed_later_keeps_to_the_read_it_was_clicked_on(cx: &mut TestAppContext) {
    use treeterm_model::file_browser::DownloadState;
    cx.executor().allow_parking();
    let h = harness();
    std::fs::write(h.daemon.workspaces_dir().join("a.json"), body("a", None)).unwrap();
    publish(&h, &["a"]);
    let (a, b) = (h.daemon.root().join("a.bin"), h.daemon.root().join("b.bin"));
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();
    let (a, b) = (
        a.to_string_lossy().into_owned(),
        b.to_string_lossy().into_owned(),
    );
    let store = open_store(cx, &h, "client-a");
    wait_until(cx, &store, |s| loaded(s, "a"));
    let workspace = store.read_with(cx, |s, _| ws(s, "a"));
    let tab = workspace
        .update(cx, |w, cx| w.add_tab("filesystem", cx))
        .unwrap();
    let Some(TabContent::Files(files)) = workspace.read_with(cx, |w, _| w.tab_content(&tab)) else {
        panic!("not a files tab");
    };
    let out = tempfile::tempdir().unwrap();
    let state = |cx: &mut TestAppContext| files.read_with(cx, |f, _| f.download_state().clone());
    let holds =
        |path: &std::path::Path, bytes: &[u8]| std::fs::read(path).is_ok_and(|read| read == bytes);

    // Download clicked on a, b picked while the save panel is open, then the panel
    // confirmed: a is saved, and b's button stays at Idle.
    files.update(cx, |f, cx| f.select_file(&a, cx));
    let clicked = files.read_with(cx, |f, _| f.reads());
    files.update(cx, |f, cx| f.select_file(&b, cx));
    let a_copy = out.path().join("a.bin");
    files.update(cx, |f, cx| f.download(&a, a_copy.clone(), clicked, cx));
    assert_eq!(state(cx), DownloadState::Idle);
    wait_until(cx, &files, |_| holds(&a_copy, b"a"));
    cx.run_until_parked();
    assert_eq!(state(cx), DownloadState::Idle);

    // Two save panels confirmed for one file: neither download cancels the other.
    let (first, second) = (out.path().join("b1.bin"), out.path().join("b2.bin"));
    files.update(cx, |f, cx| f.download(&b, first.clone(), f.reads(), cx));
    files.update(cx, |f, cx| f.download(&b, second.clone(), f.reads(), cx));
    assert_eq!(state(cx), DownloadState::Downloading);
    wait_until(cx, &files, |f| {
        *f.download_state() == DownloadState::Idle && holds(&first, b"b") && holds(&second, b"b")
    });
}

#[gpui_kit::test]
fn review_shows_both_sides_of_a_changed_image(cx: &mut TestAppContext) {
    use treeterm_model::review::{ImageSides, ReviewContent};
    cx.executor().allow_parking();
    let h = harness();
    publish(&h, &[]);
    let repo = TempRepo::new(&h);
    // Not real PNGs: the review only moves the bytes.
    std::fs::write(repo.path.join("logo.png"), b"\x89PNG-before").unwrap();
    repo.git(&["add", "logo.png"]);
    repo.git(&["commit", "-q", "-m", "logo"]);
    std::fs::write(repo.path.join("logo.png"), b"\x89PNG-after!").unwrap();
    // An AVIF is an image too (`isImagePath`); added, so it has no before side.
    let avif = b"\0\0\0\x1cftypavif\0\0\0\0avifmif1miaf".to_vec();
    std::fs::write(repo.path.join("photo.avif"), &avif).unwrap();
    repo.git(&["add", "photo.avif"]);
    let store = open_store(cx, &h, "client-a");
    let root = open_repo_workspace(cx, &store, &repo);
    let workspace = store.read_with(cx, |s, _| ws(s, &root));
    let tab = workspace
        .update(cx, |w, cx| {
            w.add_tab_with(
                "review",
                serde_json::json!({ "viewMode": "uncommitted" }),
                cx,
            )
        })
        .unwrap();
    let Some(TabContent::Review(review)) = workspace.read_with(cx, |w, _| w.tab_content(&tab))
    else {
        panic!("not a review tab");
    };
    wait_until(cx, &review, |r| {
        matches!(r.content(), ReviewContent::Uncommitted(_))
    });
    // Every image file shown loads inline under its header.
    wait_until(cx, &review, |r| {
        matches!(
            r.image("logo.png"),
            Some(ImageSides::Loaded { .. } | ImageSides::Failed(_))
        )
    });
    let sides = review.read_with(cx, |r, _| r.image("logo.png").cloned());
    let Some(ImageSides::Loaded { before, after }) = sides else {
        panic!("not loaded: {sides:?}");
    };
    assert_eq!(
        before.as_deref().map(Vec::as_slice),
        Some(&b"\x89PNG-before"[..])
    );
    assert_eq!(
        after.as_deref().map(Vec::as_slice),
        Some(&b"\x89PNG-after!"[..])
    );
    wait_until(cx, &review, |r| {
        matches!(r.image("photo.avif"), Some(ImageSides::Loaded { .. }))
    });
    let sides = review.read_with(cx, |r, _| r.image("photo.avif").cloned());
    let Some(ImageSides::Loaded { before, after }) = sides else {
        panic!("not loaded: {sides:?}");
    };
    assert_eq!(before, None);
    assert_eq!(after.as_deref(), Some(&avif));

    // An image's header refresh reads its sides again (and its diff, not asked for before).
    std::fs::write(repo.path.join("logo.png"), b"\x89PNG-again!").unwrap();
    review.update(cx, |r, cx| r.refresh_file("logo.png", cx));
    assert!(matches!(
        review.read_with(cx, |r, _| r.image("logo.png").cloned()),
        Some(ImageSides::Loading)
    ));
    wait_until(cx, &review, |r| {
        matches!(r.image("logo.png"), Some(ImageSides::Loaded { .. }))
    });
    let Some(ImageSides::Loaded { after, .. }) =
        review.read_with(cx, |r, _| r.image("logo.png").cloned())
    else {
        unreachable!()
    };
    assert_eq!(
        after.as_deref().map(Vec::as_slice),
        Some(&b"\x89PNG-again!"[..])
    );
}
