//! Root store: every connection (the local daemon and ssh remotes) and, for each connected
//! one, its session store. Port of the session half of `src/renderer/store/app.ts` over
//! `treeterm_core::connection::ConnectionManager` (Electron's `connectionManager.ts`).
//!
//! The manager owns connecting, liveness and reconnecting. Each `Connected` status carries a
//! new connection generation; its session store is built on it. When a connection is lost
//! the store is kept, told it is disconnected: it is shown dimmed and defers its body
//! writes. When the next generation connects, the kept store writes those bodies on it
//! (`handleReconnected`'s flush) and a fresh one is built. Once that one has loaded its
//! session, the kept store is disposed explicitly (a ghost store left alive keeps writing the
//! same files as its replacement); if the generation is lost before, it is kept again.
//!
//! Where the window lands once a connection's session is restored is decided here too
//! (`local:connect`, `addRemoteSession`): see [`AppEvent::ShowSession`].

use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt as _;
use gpui_kit::{App, AppContext as _, Context, Entity, Subscription, Task};
use indexmap::IndexMap;
use treeterm_core::connection::dialer::GrpcDialer;
use treeterm_core::connection::process::{ProcessSpawner, TokioSpawner};
use treeterm_core::connection::ssh::DaemonBinaries;
use treeterm_core::connection::{
    ConnectPhase, ConnectionErrorKind, ConnectionId, ConnectionInfo, ConnectionManager,
    ConnectionStatus, ConnectionTarget, OutdatedDaemon, SshEnvironment, WatchFailure,
};
use treeterm_core::daemon::{DaemonConnection, ShutdownError};
use treeterm_core::exec::ExecApi;
use treeterm_core::local_daemon::LocalDaemonSpec;
use treeterm_core::rt::{Fut, Rt};
use treeterm_core::settings::SshConnectionConfig;
use treeterm_core::wire::workspace_file::WorktreeSettings;

use crate::daemon_update::DaemonUpdateModel;
use crate::session_store::{
    ConnectionStatus as SessionConnection, Restore, SessionEvent, SessionState, SessionStore,
};
use crate::settings_store::SettingsStore;
use crate::tool_tabs::ssh_upload::UploadTabs;
use crate::traffic::ConnectionTraffic;

/// What a connection is doing, with its session store once connected.
#[derive(Clone)]
pub enum ConnState {
    Connecting(ConnectPhase),
    Connected(Entity<SessionStore>),
    /// Lost; the manager retries with backoff.
    Reconnecting {
        attempt: u32,
        error: String,
    },
    /// The first connect failed, its session did not load, or reconnecting was stopped.
    /// `hash_mismatch`: the remote daemon is outdated (offer refresh / connect anyway).
    Failed {
        error: String,
        hash_mismatch: bool,
    },
}

/// One connection in the sidebar.
pub struct SessionSlot {
    pub id: ConnectionId,
    pub target: ConnectionTarget,
    /// While a kept store hands over to the next generation, the state stays the one the
    /// connection was lost with.
    pub state: ConnState,
    previous: Previous,
    /// Where the window goes once the session is restored.
    landing: Landing,
    /// The connection's download meters: they outlive its generations, and a failed
    /// connection replaced by a new connect keeps them.
    traffic: Entity<ConnectionTraffic>,
    /// Whether its daemon is the build this app ships.
    update: Entity<DaemonUpdateModel>,
    _events: Option<Subscription>,
}

/// Where the window goes once a connection's session is restored (`setActiveView` after
/// `handleRestore`).
enum Landing {
    /// It keeps to what it shows: a reconnect, or the landing is done.
    Stay,
    /// The session's first workspace, if it has one: its first connection (`local:connect`,
    /// or a first connect that failed, retried).
    FirstWorkspace,
    /// A connect call (`addRemoteSession`): the session's first workspace, or, on a remote
    /// session with none, a new one at the remote `$HOME`.
    FirstOrHome,
    /// Resolving the remote `$HOME` for that new workspace.
    ResolvingHome(Task<()>),
}

/// The last connection generation's session store, kept while the connection is down, as
/// Electron keeps the store and dims its tree.
enum Previous {
    Nothing,
    /// Disconnected: shown dimmed and inert; its body writes are deferred.
    Kept(Entity<SessionStore>),
    /// The next generation is up: the store writes its deferred bodies on it
    /// ([`SessionStore::hand_over`]), then a fresh store is built on it.
    HandingOver {
        session: Entity<SessionStore>,
        task: Task<()>,
    },
    /// The fresh store is loading its session. The last one, its bodies written and its
    /// writes deferred again, is disposed once that store is restored; if the generation is
    /// lost first, it is kept again, with its workspaces and the one it had active. (Electron
    /// replaces the store only once the new connection's session has loaded:
    /// `connection:reconnected` follows `watch.initial`.)
    Replacing(Entity<SessionStore>),
}

impl SessionSlot {
    pub fn update(&self) -> &Entity<DaemonUpdateModel> {
        &self.update
    }

    /// "LOCAL", or the ssh label / `user@host`.
    pub fn name(&self) -> String {
        crate::session_names::default_name(&self.target)
    }

    pub fn is_local(&self) -> bool {
        matches!(self.target, ConnectionTarget::Local)
    }

    /// The connection's download meters (Main's `getByteCounter(connectionId)`, which the
    /// slot's lookup by id makes unable to miss).
    pub fn traffic(&self) -> &Entity<ConnectionTraffic> {
        &self.traffic
    }

    /// The session store of the connected generation.
    pub fn session(&self) -> Option<&Entity<SessionStore>> {
        match &self.state {
            ConnState::Connected(session) => Some(session),
            ConnState::Connecting(_)
            | ConnState::Reconnecting { .. }
            | ConnState::Failed { .. } => None,
        }
    }

    /// The session store the window shows: the connected one, else the last generation's
    /// while the connection is down (dimmed and inert).
    pub fn shown_session(&self) -> Option<&Entity<SessionStore>> {
        self.session().or(self.previous_session())
    }

    /// The last generation's store, kept while the connection is down or being replaced.
    fn previous_session(&self) -> Option<&Entity<SessionStore>> {
        match &self.previous {
            Previous::Nothing => None,
            Previous::Kept(session)
            | Previous::HandingOver { session, .. }
            | Previous::Replacing(session) => Some(session),
        }
    }

    /// The session store whose session has loaded: the connected generation's, else the last
    /// one's, kept while the connection is down or until its replacement has loaded (Electron
    /// keeps a connection's store until the next one's session has loaded).
    fn loaded_session(&self, cx: &App) -> Option<&Entity<SessionStore>> {
        self.session()
            .into_iter()
            .chain(self.previous_session())
            .find(|session| matches!(session.read(cx).state(), SessionState::Live))
    }
}

/// What the right side shows while the window shows no session: Electron's `activeView` is
/// null (nothing picked yet, or the session it named was disconnected). Until the first
/// connection's session has loaded, that connection's start-up; then App.tsx's empty state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdlePane {
    /// The splash (`loading.html`: "TreeTerm", a spinner, "Connecting to daemon..."): the
    /// first connection (the local daemon, at start-up) is connecting or loading its session.
    Splash,
    /// That connection was lost before its session loaded; the manager retries.
    Reconnecting { attempt: u32, error: String },
    /// That connection failed before its session loaded.
    Failed { error: String },
    /// "Select a workspace to get started": no connection is left, or the first one's session
    /// has loaded and nothing is picked.
    SelectWorkspace,
}

/// Something the windows should react to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    /// A workspace was marked unread: ding if sound is on, and notify a window in the
    /// background.
    Attention {
        connection: ConnectionId,
        workspace: String,
    },
    /// A connect from the connection picker started (`startRemoteConnect`): the window shows
    /// the connection's session pane while it connects.
    ShowSessionPane(ConnectionId),
    /// A connection's session was restored with a workspace active (`local:connect`,
    /// `addRemoteSession`): the window shows it.
    ShowSession(ConnectionId),
}

/// Where a workspace for a remote session without any opens (`addRemoteSession`): the
/// remote `$HOME`, else (with a warning) `/home/<user>`.
pub async fn default_remote_workspace_path(exec: &dyn ExecApi, user: &str) -> String {
    match treeterm_core::worktree_registry::resolve_homedir(exec).await {
        Ok(home) => home,
        Err(error) => {
            let fallback = format!("/home/{user}");
            tracing::warn!(%error, %fallback, "Failed to resolve remote home, falling back");
            fallback
        }
    }
}

impl gpui_kit::EventEmitter<AppEvent> for AppStore {}

pub struct AppStore {
    /// The LLM client every session's analyzers share (`None` if it could not be built).
    llm: Option<crate::analyzer::LlmService>,
    settings: Entity<SettingsStore>,
    /// Identifies this process to the daemon (`sender_id`, `listener_id`), so it can skip
    /// echoes of its own session updates. One per process: windows share stores.
    client_id: String,
    manager: ConnectionManager<GrpcDialer>,
    sessions: IndexMap<ConnectionId, SessionSlot>,
    /// The ssh connections' Upload tab models: they outlive the connections' generations.
    uploads: Entity<UploadTabs>,
    /// Where Exit and Kill Daemon reaches the local daemon, on `rt`.
    rt: Rt,
    local_socket: PathBuf,
    _status: Task<()>,
}

impl AppStore {
    pub fn new(
        rt: Rt,
        spec: LocalDaemonSpec,
        settings: Entity<SettingsStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Remote hosts get the musl daemons shipped next to the local one.
        let daemon_dir = spec
            .binary
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        let ssh = SshEnvironment {
            daemon_binaries: DaemonBinaries::new(daemon_dir),
            forward_socket_dir: treeterm_core::connection::socket_path::forward_socket_dir(
                treeterm_core::paths::current_uid(),
            ),
        };
        Self::with_ssh(rt, spec, Arc::new(TokioSpawner), ssh, settings, cx)
    }

    /// [`AppStore::new`] with ssh run by `spawner` in `ssh` (tests use a fake ssh host).
    pub fn with_ssh(
        rt: Rt,
        spec: LocalDaemonSpec,
        spawner: Arc<dyn ProcessSpawner>,
        ssh: SshEnvironment,
        settings: Entity<SettingsStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let llm = match crate::analyzer::LlmService::http(rt.clone()) {
            Ok(llm) => Some(llm.with_rules(settings.read(cx).screen_rules())),
            Err(error) => {
                tracing::error!(%error, "no LLM client: AI-harness analysis is off");
                None
            }
        };
        let local_socket = spec.socket_path.clone();
        let mut manager =
            ConnectionManager::new(rt.clone(), GrpcDialer::new(rt.clone(), spec), spawner, ssh);
        // Subscribe before connecting so no status is missed.
        let mut updates = manager.status_changes();
        let status = cx.spawn(async move |this, cx| {
            while let Some(info) = updates.next().await {
                if this
                    .update(cx, |store, cx| store.on_status(info, cx))
                    .is_err()
                {
                    return;
                }
            }
        });
        let local = manager.connect_local();
        let mut store = Self {
            llm,
            settings,
            client_id: uuid::Uuid::new_v4().to_string(),
            manager,
            sessions: IndexMap::new(),
            uploads: cx.new(|_| UploadTabs::default()),
            rt,
            local_socket,
            _status: status,
        };
        store.insert_slot(local.id().clone(), ConnectionTarget::Local, cx);
        store
    }

    fn insert_slot(&mut self, id: ConnectionId, target: ConnectionTarget, cx: &mut Context<Self>) {
        self.sessions
            .entry(id.clone())
            .or_insert_with(|| SessionSlot {
                id,
                target,
                state: ConnState::Connecting(ConnectPhase::Daemon),
                previous: Previous::Nothing,
                landing: Landing::Stay,
                traffic: cx.new(ConnectionTraffic::new),
                update: cx.new(|_| DaemonUpdateModel::default()),
                _events: None,
            });
    }

    /// Replace the connection's daemon in place by the build this app ships.
    pub fn update_daemon(&self, id: &ConnectionId, cx: &mut Context<Self>) {
        let Some(slot) = self.sessions.get(id) else {
            return;
        };
        match self.manager.update_daemon(id) {
            Ok(update) => slot.update.update(cx, |model, cx| model.start(update, cx)),
            // Only offered while connected.
            Err(error) => tracing::warn!(%id, %error, "daemon not updated"),
        }
    }

    /// Connections in sidebar order (local first, then remotes as connected).
    pub fn sessions(&self) -> impl Iterator<Item = &SessionSlot> {
        self.sessions.values()
    }

    pub fn session_slot(&self, id: &ConnectionId) -> Option<&SessionSlot> {
        self.sessions.get(id)
    }

    /// What the right side shows while the window shows no session.
    pub fn idle_pane(&self, cx: &App) -> IdlePane {
        let Some(slot) = self.sessions.values().next() else {
            return IdlePane::SelectWorkspace; // every connection was disconnected
        };
        if slot.loaded_session(cx).is_some() {
            return IdlePane::SelectWorkspace;
        }
        match &slot.state {
            ConnState::Connecting(_) | ConnState::Connected(_) => IdlePane::Splash,
            ConnState::Reconnecting { attempt, error } => IdlePane::Reconnecting {
                attempt: *attempt,
                error: error.clone(),
            },
            ConnState::Failed { error, .. } => IdlePane::Failed {
                error: error.clone(),
            },
        }
    }

    /// The local connection's session store, when connected.
    pub fn local_session(&self) -> Option<Entity<SessionStore>> {
        self.sessions
            .values()
            .find(|slot| slot.is_local())
            .and_then(|slot| slot.session().cloned())
    }

    pub fn manager(&self) -> &ConnectionManager<GrpcDialer> {
        &self.manager
    }

    pub fn settings(&self) -> &Entity<SettingsStore> {
        &self.settings
    }

    /// The ssh connections' Upload tab models.
    pub fn upload_tabs(&self) -> &Entity<UploadTabs> {
        &self.uploads
    }

    /// The connection picker's Connect (`startRemoteConnect`, then `ssh.connect`): the window
    /// shows the session pane while it connects, then lands as with
    /// [`AppStore::connect_remote`].
    pub fn start_remote_connect(
        &mut self,
        config: SshConnectionConfig,
        outdated: OutdatedDaemon,
        cx: &mut Context<Self>,
    ) {
        // A remote connection's id is its saved connection's.
        cx.emit(AppEvent::ShowSessionPane(ConnectionId::new(
            config.id.clone(),
        )));
        self.connect_remote(config, outdated, cx);
    }

    /// Connect to an ssh host (`ssh.connect`, then `addRemoteSession`). An existing healthy
    /// connection is kept. Once its session is restored the window shows its first
    /// workspace; a session with none gets one at the remote `$HOME`.
    pub fn connect_remote(
        &mut self,
        config: SshConnectionConfig,
        outdated: OutdatedDaemon,
        cx: &mut Context<Self>,
    ) {
        let target = ConnectionTarget::Remote(Arc::new(config.clone()));
        let settled = self.manager.connect_remote(config, outdated);
        let id = settled.id().clone();
        // A replaced (failed) connection starts over as connecting.
        if let Some(slot) = self.sessions.get_mut(&id)
            && !matches!(slot.state, ConnState::Connected(_))
        {
            slot.state = ConnState::Connecting(ConnectPhase::Bootstrap);
        }
        self.insert_slot(id.clone(), target, cx);
        if let Some(slot) = self.sessions.get_mut(&id) {
            slot.landing = Landing::FirstOrHome;
        }
        // The kept connection's session is restored already: land now.
        let restored = self
            .sessions
            .get(&id)
            .and_then(SessionSlot::session)
            .filter(|session| matches!(session.read(cx).state(), SessionState::Live))
            .cloned();
        if let Some(session) = restored {
            self.land(&id, &session, cx);
        }
        cx.notify();
    }

    /// Close a connection; its sidebar entry goes away (local reconnects stay possible
    /// through the manager only on the next start).
    pub fn disconnect(&mut self, id: &ConnectionId, cx: &mut Context<Self>) {
        self.manager.disconnect(id);
        if let Some(slot) = self.sessions.shift_remove(id) {
            self.retire(slot, cx);
        }
        cx.notify();
    }

    /// Connect again to an outdated remote daemon, refreshing it or accepting it.
    pub fn reconnect_outdated(
        &mut self,
        id: &ConnectionId,
        outdated: OutdatedDaemon,
        cx: &mut Context<Self>,
    ) {
        let config = match self.sessions.get(id).map(|slot| &slot.target) {
            Some(ConnectionTarget::Remote(config)) => (**config).clone(),
            Some(ConnectionTarget::Local) | None => return,
        };
        self.connect_remote(config, outdated, cx);
    }

    /// Retry a failed connection.
    pub fn reconnect(&self, id: &ConnectionId) {
        self.manager.reconnect(id);
    }

    /// Skip the backoff wait.
    pub fn reconnect_now(&self, id: &ConnectionId) {
        self.manager.reconnect_now(id);
    }

    /// Stop retrying (the connection fails with "Reconnection cancelled").
    pub fn cancel_reconnect(&self, id: &ConnectionId) {
        self.manager.cancel_reconnect(id);
    }

    /// The connection is closed for good: dispose its stores. A kept store's unsaved bodies
    /// go with it, as with Electron's `disconnectSession`, and so do its Upload tabs' models.
    fn retire(&self, slot: SessionSlot, cx: &mut Context<Self>) {
        self.uploads
            .update(cx, |uploads, _| uploads.forget_connection(&slot.id));
        if let ConnState::Connected(session) = slot.state {
            session.update(cx, |session, cx| session.dispose(cx));
        }
        match slot.previous {
            Previous::Nothing => {}
            Previous::Kept(session)
            | Previous::HandingOver { session, .. }
            | Previous::Replacing(session) => {
                session.update(cx, |session, cx| session.dispose(cx));
            }
        }
    }

    /// The connected generation, if any, is gone: keep its store, told it is disconnected
    /// (`handleConnectionStatusChange`). A hand-over in progress stops (its task is
    /// dropped); the store defers its writes again until the next generation. A store that
    /// had not loaded its session yet is disposed, and the one it was replacing is kept. The
    /// caller sets the state the new status carries.
    fn keep_previous(slot: &mut SessionSlot, cx: &mut Context<Self>) {
        let connected = match &slot.state {
            ConnState::Connected(session) => {
                slot._events = None;
                Some(session.clone())
            }
            ConnState::Connecting(_)
            | ConnState::Reconnecting { .. }
            | ConnState::Failed { .. } => None,
        };
        let kept = match (
            std::mem::replace(&mut slot.previous, Previous::Nothing),
            connected,
        ) {
            (Previous::Replacing(session), Some(unloaded)) => {
                unloaded.update(cx, |s, cx| s.dispose(cx));
                Some(session)
            }
            (
                Previous::Nothing | Previous::Kept(_) | Previous::HandingOver { .. },
                Some(session),
            ) => Some(session),
            (
                Previous::Kept(session)
                | Previous::HandingOver { session, .. }
                | Previous::Replacing(session),
                None,
            ) => Some(session),
            (Previous::Nothing, None) => None,
        };
        if let Some(session) = kept {
            session.update(cx, |s, cx| {
                s.set_connection_status(SessionConnection::Disconnected, cx)
            });
            slot.previous = Previous::Kept(session);
        }
    }

    fn on_status(&mut self, info: ConnectionInfo<DaemonConnection>, cx: &mut Context<Self>) {
        let ConnectionInfo { id, target, status } = info;
        if matches!(status, ConnectionStatus::Disconnected) {
            if let Some(slot) = self.sessions.shift_remove(&id) {
                self.retire(slot, cx);
            }
            cx.notify();
            return;
        }
        self.insert_slot(id.clone(), target, cx);
        let Some(slot) = self.sessions.get_mut(&id) else {
            return;
        };
        // Every status change after Connected means that generation is gone.
        Self::keep_previous(slot, cx);
        // A home lookup on it is dropped; the next session lands instead.
        if let Landing::ResolvingHome(_) = slot.landing {
            slot.landing = Landing::FirstOrHome;
        }
        match status {
            ConnectionStatus::Connecting { phase } => slot.state = ConnState::Connecting(phase),
            ConnectionStatus::Connected { daemon } => {
                tracing::info!(%id, "connected");
                match self.manager.daemon_update(&id) {
                    Ok(check) => slot
                        .update
                        .update(cx, |update, cx| update.connected(check, cx)),
                    // Already lost again.
                    Err(error) => tracing::debug!(%id, %error, "daemon build not checked"),
                }
                let received = daemon.received().clone();
                slot.traffic
                    .update(cx, |traffic, cx| traffic.attach_generation(received, cx));
                match std::mem::replace(&mut slot.previous, Previous::Nothing) {
                    Previous::Nothing => {
                        // The connection's first session (also a failed first connect,
                        // retried) shows its first workspace, unless a connect call asked
                        // for more.
                        if matches!(slot.landing, Landing::Stay) {
                            slot.landing = Landing::FirstWorkspace;
                        }
                        self.connect_session(&id, daemon, Restore::FirstRef, cx);
                    }
                    Previous::Kept(session)
                    | Previous::HandingOver { session, .. }
                    | Previous::Replacing(session) => {
                        self.hand_over(&id, session, daemon, cx);
                    }
                }
            }
            ConnectionStatus::Reconnecting { attempt, error } => {
                tracing::warn!(%id, attempt, %error, "reconnecting");
                slot.state = ConnState::Reconnecting {
                    attempt,
                    error: error.to_string(),
                };
            }
            ConnectionStatus::Error { error } => {
                tracing::error!(%id, %error, "connection failed");
                slot.state = ConnState::Failed {
                    hash_mismatch: error.kind() == ConnectionErrorKind::DaemonHashMismatch,
                    error: error.to_string(),
                };
                // The connect ended: the window keeps showing the failure.
                slot.landing = Landing::Stay;
                // A store whose session never loaded has nothing to keep: the connect ends
                // without a session (Electron's `ssh:connect` returns none).
                if let Previous::Kept(session) = &slot.previous
                    && !matches!(session.read(cx).state(), SessionState::Live)
                {
                    session.update(cx, |session, cx| session.dispose(cx));
                    slot.previous = Previous::Nothing;
                }
            }
            ConnectionStatus::Disconnected => {} // handled above
        }
        cx.notify();
    }

    /// Build the session store of a new connection generation; `restore` is what it makes
    /// active once restored.
    fn connect_session(
        &mut self,
        id: &ConnectionId,
        daemon: DaemonConnection,
        restore: Restore,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.sessions.get(id) else {
            return;
        };
        tracing::info!(%id, "creating new session store");
        let (client_id, settings, llm) = (
            self.client_id.clone(),
            self.settings.clone(),
            self.llm.clone(),
        );
        let traffic = slot.traffic.clone();
        let remote = (!slot.is_local()).then(|| crate::web_app::RemoteHost {
            app: cx.weak_entity(),
            connection: id.clone(),
            uploads: self.uploads.clone(),
        });
        let session = cx.new(|cx| {
            let mut session = SessionStore::new(daemon, client_id, settings, llm, traffic, cx);
            session.set_restore(restore);
            session.use_worktree_registry();
            if let Some(remote) = remote {
                session.set_remote_host(remote);
            }
            session
        });
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        let owned = id.clone();
        let events =
            cx.subscribe(
                &session,
                move |store, session, event: &SessionEvent, cx| match event {
                    SessionEvent::Failed(reason) => {
                        store.on_session_failed(&owned, session, reason, cx)
                    }
                    SessionEvent::LoadFailed(failure) => {
                        store.on_session_load_failed(&owned, session, failure.clone(), cx)
                    }
                    SessionEvent::Restored => store.on_restored(&owned, &session, cx),
                    SessionEvent::WorkspaceRemoved(workspace) => {
                        store
                            .uploads
                            .update(cx, |uploads, _| uploads.forget_workspace(&owned, workspace));
                    }
                    SessionEvent::AttentionRecorded(workspace) => {
                        cx.emit(AppEvent::Attention {
                            connection: owned.clone(),
                            workspace: workspace.clone(),
                        });
                    }
                },
            );
        let Some(slot) = self.sessions.get_mut(id) else {
            return;
        };
        slot._events = Some(events);
        slot.state = ConnState::Connected(session);
    }

    /// The next generation is up while the last one's store is kept (`handleReconnected`):
    /// the kept store writes its deferred bodies on the new connection, then a fresh store
    /// is built to replace it. Until then the slot keeps the state the connection was lost
    /// with.
    fn hand_over(
        &mut self,
        id: &ConnectionId,
        session: Entity<SessionStore>,
        daemon: DaemonConnection,
        cx: &mut Context<Self>,
    ) {
        tracing::info!(%id, session = %session.read(cx).session_id(), "connection reconnected");
        let flush = session.update(cx, |s, cx| s.hand_over(daemon.clone(), cx));
        let owned = id.clone();
        let task = cx.spawn(async move |this, cx| {
            flush.await;
            match this.update(cx, |store, cx| store.finish_hand_over(&owned, daemon, cx)) {
                Ok(()) | Err(_) => {} // Err: the app is shutting down
            }
        });
        if let Some(slot) = self.sessions.get_mut(id) {
            slot.previous = Previous::HandingOver { session, task };
        }
    }

    fn finish_hand_over(
        &mut self,
        id: &ConnectionId,
        daemon: DaemonConnection,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.sessions.get_mut(id) else {
            return;
        };
        let Previous::HandingOver { session, task } =
            std::mem::replace(&mut slot.previous, Previous::Nothing)
        else {
            unreachable!("a hand-over that is replaced is cancelled with its task");
        };
        // This very task is finishing: detach it rather than cancel it mid-poll.
        task.detach();
        // The new store keeps the workspace this one had active.
        let restore = match session.read(cx).active_workspace() {
            Some(workspace) => Restore::Workspace(workspace.to_owned()),
            None => Restore::FirstRef,
        };
        // Its bodies are written; it writes nothing more unless it is kept again.
        session.update(cx, |s, cx| {
            s.set_connection_status(SessionConnection::Disconnected, cx)
        });
        self.connect_session(id, daemon, restore, cx);
        if let Some(slot) = self.sessions.get_mut(id) {
            slot.previous = Previous::Replacing(session);
        }
        cx.notify();
    }

    /// The connection's session store was restored: the window lands where the connection
    /// asked, and a remote's saved port forwards start.
    fn on_restored(
        &mut self,
        id: &ConnectionId,
        session: &Entity<SessionStore>,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self
            .sessions
            .get_mut(id)
            .filter(|slot| slot.session() == Some(session))
        else {
            return;
        };
        // The store it replaces is done with (`handleReconnected` disposes it).
        match std::mem::replace(&mut slot.previous, Previous::Nothing) {
            Previous::Replacing(replaced) => replaced.update(cx, |s, cx| s.dispose(cx)),
            other => slot.previous = other,
        }
        // `autoStartPortForwards`, after each connect's session loaded: the manager starts
        // them once per connection (its reconnects restart them), so a connect that replaced
        // a stale connection, and its forwards with it, starts them again.
        if !slot.is_local()
            && let Err(error) = self.manager.start_saved_port_forwards(id)
        {
            tracing::error!(%error, "cannot start saved port forwards");
        }
        self.land(id, session, cx);
    }

    /// Where the window goes, now that `session` (the connection's, restored) can show it
    /// (`setActiveView` in `local:connect` and `addRemoteSession`).
    fn land(&mut self, id: &ConnectionId, session: &Entity<SessionStore>, cx: &mut Context<Self>) {
        let Some(slot) = self.sessions.get_mut(id) else {
            return;
        };
        let first = session.read(cx).workspace_ids().next().cloned();
        match (std::mem::replace(&mut slot.landing, Landing::Stay), first) {
            (Landing::Stay, _) => {}
            // Restoring made the first one active.
            (Landing::FirstWorkspace, Some(_)) => cx.emit(AppEvent::ShowSession(id.clone())),
            // Electron: "No workspaces to restore".
            (Landing::FirstWorkspace, None) => {}
            // The first one, also when the session was live already or a reconnect kept
            // another one active.
            (Landing::FirstOrHome | Landing::ResolvingHome(_), Some(first)) => {
                session.update(cx, |s, cx| s.set_active_workspace(first, cx));
                cx.emit(AppEvent::ShowSession(id.clone()));
            }
            (Landing::FirstOrHome | Landing::ResolvingHome(_), None) => match &slot.target {
                ConnectionTarget::Remote(config) => {
                    let exec = session.read(cx).connection().exec_client();
                    let (owned, user) = (id.clone(), config.user.clone());
                    let task = cx.spawn(async move |this, cx| {
                        let path = default_remote_workspace_path(&exec, &user).await;
                        match this.update(cx, |store, cx| store.open_home(&owned, path, cx)) {
                            Ok(()) | Err(_) => {} // Err: the app is shutting down
                        }
                    });
                    slot.landing = Landing::ResolvingHome(task);
                }
                ConnectionTarget::Local => {}
            },
        }
    }

    /// The remote `$HOME` (`path`) is resolved: open it as a workspace of the connection's
    /// session and show it (`addWorkspace`).
    fn open_home(&mut self, id: &ConnectionId, path: String, cx: &mut Context<Self>) {
        let Some(slot) = self.sessions.get_mut(id) else {
            return;
        };
        let Landing::ResolvingHome(task) = std::mem::replace(&mut slot.landing, Landing::Stay)
        else {
            unreachable!("a landing that is replaced cancels its task");
        };
        // This very task is finishing: detach it rather than cancel it mid-poll.
        task.detach();
        let ConnState::Connected(session) = &slot.state else {
            unreachable!("a status change ends the lookup (on_status)");
        };
        tracing::info!(%id, %path, "no workspaces: opening the remote home");
        session.update(cx, |s, cx| {
            s.open_workspace(path, WorktreeSettings::default(), cx)
        });
        cx.emit(AppEvent::ShowSession(id.clone()));
    }

    /// The session store's own watch died before the manager noticed: force a new
    /// generation (the store is kept when the status changes, and hands over to it).
    fn on_session_failed(
        &mut self,
        id: &ConnectionId,
        session: Entity<SessionStore>,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        let current = self.sessions.get(id).and_then(SessionSlot::session);
        if current != Some(&session) {
            return; // already replaced
        }
        tracing::warn!(%id, %reason, "session watch lost; reconnecting");
        if let Err(error) = self.manager.force_reconnect(id) {
            tracing::error!(%error, "cannot reconnect");
        }
        cx.notify();
    }

    /// The connection's session store could not load its session: the manager ends the
    /// connect with Electron's error (or, if its heartbeat saw the session, starts a new
    /// generation). The status that follows retires the store.
    fn on_session_load_failed(
        &mut self,
        id: &ConnectionId,
        session: Entity<SessionStore>,
        failure: WatchFailure,
        cx: &mut Context<Self>,
    ) {
        let current = self.sessions.get(id).and_then(SessionSlot::session);
        if current != Some(&session) {
            return; // already replaced
        }
        tracing::error!(%id, reason = failure.message(), "session did not load");
        if let Err(error) = self.manager.session_load_failed(id, failure) {
            tracing::error!(%error, "cannot end the connect");
        }
        cx.notify();
    }

    /// Write a remote connection's saved port forwards back to its saved connection in the
    /// settings (`syncSavedPortForwards`).
    pub fn save_port_forwards(&mut self, id: &ConnectionId, cx: &mut Context<Self>) {
        let specs = self.manager.saved_port_forward_specs(id);
        let key = id.as_str().to_owned();
        self.settings.update(cx, |settings, cx| {
            settings.update(
                move |s| {
                    if let Some(saved) = s.ssh.saved_connections.iter_mut().find(|c| c.id == key) {
                        saved.port_forwards = specs;
                    }
                },
                cx,
            )
        });
    }

    /// Exit and Kill Daemon: stop the local daemon (and with it every local PTY), also while
    /// the local connection is down or failed (`quitAndKillDaemon`'s temporary client).
    pub fn shutdown_daemon(&self) -> Fut<Result<(), ShutdownError>> {
        treeterm_core::daemon::shutdown_daemon(&self.rt, &self.local_socket)
    }

    /// The active worktree workspaces of every connection's session, as `(name, branch)`:
    /// closing the app asks first when there are any (`onCloseConfirm` walks every session
    /// store). A lost connection's are read from its session kept while it is down.
    pub fn unmerged_sub_workspaces(&self, cx: &App) -> Vec<(String, Option<String>)> {
        self.sessions
            .values()
            .filter_map(|slot| slot.loaded_session(cx))
            .flat_map(|session| session.read(cx).unmerged_sub_workspaces(cx))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures::StreamExt as _;
    use futures::stream::BoxStream;
    use treeterm_core::exec::{ExecApi, ExecError, ExecEvent, ExecRequest};

    use super::default_remote_workspace_path;

    /// Every call plays `events`; the requests are kept.
    struct ScriptedExec {
        events: Vec<Result<ExecEvent, ExecError>>,
        calls: Mutex<Vec<ExecRequest>>,
    }

    impl ScriptedExec {
        fn new(events: Vec<Result<ExecEvent, ExecError>>) -> Self {
            Self {
                events,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl ExecApi for ScriptedExec {
        fn start(&self, request: ExecRequest) -> BoxStream<'static, Result<ExecEvent, ExecError>> {
            self.calls.lock().unwrap().push(request);
            futures::stream::iter(self.events.clone()).boxed()
        }
    }

    fn resolve(exec: &ScriptedExec) -> String {
        futures::executor::block_on(default_remote_workspace_path(exec, "alice"))
    }

    fn prints(stdout: &str, code: i32) -> ScriptedExec {
        ScriptedExec::new(vec![
            Ok(ExecEvent::Stdout(stdout.as_bytes().to_vec())),
            Ok(ExecEvent::Exit { code }),
        ])
    }

    #[test]
    fn the_remote_home_is_what_the_host_echoes() {
        let exec = prints("/root\n", 0);
        assert_eq!(resolve(&exec), "/root");
        let calls = exec.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            (calls[0].cwd.as_str(), calls[0].command.as_str()),
            ("/", "sh")
        );
        assert_eq!(calls[0].args, ["-c", "echo $HOME"]);
    }

    #[test]
    fn a_failed_or_empty_echo_falls_back_to_home_slash_user() {
        assert_eq!(resolve(&prints("/root\n", 1)), "/home/alice");
        assert_eq!(resolve(&prints("\n", 0)), "/home/alice");
    }

    #[test]
    fn an_exec_that_cannot_run_falls_back_to_home_slash_user() {
        let refused = ScriptedExec::new(vec![Err(ExecError::System("spawn failed".to_owned()))]);
        assert_eq!(resolve(&refused), "/home/alice");
    }
}
