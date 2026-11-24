use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rand::Rng;
use tokio::sync::{Mutex, mpsc};
use treeterm_proto::treeterm::*;

use crate::pty_manager::PtyManager;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn random_hex_7() -> String {
    format!("{:07x}", rand::rng().random_range(0..0x10000000u32))
}

fn generate_session_id() -> String {
    format!("session-{}-{}", now_millis(), random_hex_7())
}

/// Internal lock state — tracks the daemon-generated connection ID of the holder.
/// Never exposed via proto; only timestamps are visible to clients.
struct InternalLock {
    connection_id: String,
    acquired_at: i64,
    expires_at: i64,
}

impl InternalLock {
    fn to_proto(&self) -> SessionLock {
        SessionLock {
            acquired_at: self.acquired_at,
            expires_at: self.expires_at,
        }
    }
}

struct SessionWatcher {
    listener_id: String,
    tx: mpsc::Sender<Result<SessionWatchEvent, tonic::Status>>,
}

struct Inner {
    session: Session,
    watchers: Vec<SessionWatcher>,
    lock: Option<InternalLock>,
}

/// One session per daemon. Multiple sessions = multiple daemon instances.
#[derive(Clone)]
pub struct SessionStore {
    inner: Arc<Mutex<Inner>>,
    pty_manager: PtyManager,
}

impl SessionStore {
    pub fn new(workspace_data_dir: PathBuf) -> Self {
        let now = now_millis();
        let session = Session {
            id: generate_session_id(),
            created_at: now,
            last_activity: now,
            version: 1,
            lock: None,
            workspace_refs: vec![],
            workspace_data_dir: workspace_data_dir.to_string_lossy().into_owned(),
        };
        tracing::info!(session_id = %session.id, "session created");
        Self::with_session(session)
    }

    /// Go on with the session the daemon before this one handed over. Its connections are
    /// gone, and so is a lock one of them held.
    pub fn restore(mut session: Session, workspace_data_dir: PathBuf) -> Self {
        session.lock = None;
        session.workspace_data_dir = workspace_data_dir.to_string_lossy().into_owned();
        tracing::info!(session_id = %session.id, version = session.version, "session taken over");
        Self::with_session(session)
    }

    fn with_session(session: Session) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                session,
                watchers: Vec::new(),
                lock: None,
            })),
            pty_manager: PtyManager::new(),
        }
    }

    pub fn pty_manager(&self) -> &PtyManager {
        &self.pty_manager
    }

    /// Return a snapshot of the current session (with current lock state).
    pub async fn session(&self) -> Session {
        let inner = self.inner.lock().await;
        let mut session = inner.session.clone();
        session.lock = inner.lock.as_ref().map(InternalLock::to_proto);
        session
    }

    /// Update the session's workspace ref list. Returns `(session, accepted)`.
    ///
    /// The list is stored verbatim — workspace bodies live in JSON files the daemon
    /// never interprets.
    ///
    /// Lock enforcement: if session is locked by another connection, the update is rejected.
    /// If the sender's connection holds the lock, the `expected_version` check is skipped (holder always wins).
    /// If `expected_version` is provided and doesn't match the current version,
    /// the update is rejected and the current session is returned unchanged.
    pub async fn update_session(
        &self,
        workspace_refs: Vec<WorkspaceRef>,
        expected_version: Option<u64>,
        sender_id: &str,
        connection_id: &str,
    ) -> (Session, bool) {
        let mut inner = self.inner.lock().await;
        let now = now_millis();

        // Clear expired lock
        if inner.lock.as_ref().is_some_and(|l| l.expires_at <= now) {
            tracing::info!("session lock expired, clearing");
            inner.lock = None;
            inner.session.lock = None;
        }

        let sender_holds_lock = inner
            .lock
            .as_ref()
            .is_some_and(|l| l.connection_id == connection_id);

        // Lock check: if locked by another connection, reject
        if inner.lock.is_some() && !sender_holds_lock {
            tracing::info!(
                sender_id,
                "session update rejected: locked by another client"
            );
            let mut session = inner.session.clone();
            session.lock = inner.lock.as_ref().map(InternalLock::to_proto);
            return (session, false);
        }

        // Version check (skipped if sender holds the lock)
        if !sender_holds_lock {
            if let Some(ev) = expected_version {
                if ev != inner.session.version {
                    tracing::info!(
                        expected_version = ev,
                        actual_version = inner.session.version,
                        "session update rejected: version mismatch"
                    );
                    let mut session = inner.session.clone();
                    session.lock = inner.lock.as_ref().map(InternalLock::to_proto);
                    return (session, false);
                }
            }
        }

        inner.session.workspace_refs = workspace_refs;
        inner.session.last_activity = now;
        inner.session.version += 1;
        inner.session.lock = inner.lock.as_ref().map(InternalLock::to_proto);

        tracing::info!(version = inner.session.version, "session updated");
        (inner.session.clone(), true)
    }

    /// Acquire a session lock. Returns `(acquired, session)`.
    ///
    /// If the session is unlocked or the lock has expired, the lock is granted.
    /// If the same connection re-acquires, the TTL is refreshed (idempotent).
    /// If locked by another connection, returns `(false, current_session)`.
    pub async fn lock_session(
        &self,
        connection_id: String,
        ttl_ms: i64,
    ) -> (bool, Session) {
        let mut inner = self.inner.lock().await;
        let now = now_millis();

        // Clear expired lock
        if inner.lock.as_ref().is_some_and(|l| l.expires_at <= now) {
            tracing::info!("session lock expired, clearing");
            inner.lock = None;
            inner.session.lock = None;
        }

        // If locked by another connection, reject
        if let Some(ref lock) = inner.lock {
            if lock.connection_id != connection_id {
                tracing::info!(
                    "session lock rejected: held by another client"
                );
                let mut session = inner.session.clone();
                session.lock = inner.lock.as_ref().map(InternalLock::to_proto);
                return (false, session);
            }
        }

        // Grant or refresh lock
        let lock = InternalLock {
            connection_id: connection_id.clone(),
            acquired_at: now,
            expires_at: now + ttl_ms,
        };
        inner.session.lock = Some(lock.to_proto());
        inner.lock = Some(lock);

        // Increment version so watchers see the lock change
        inner.session.version += 1;
        inner.session.last_activity = now;

        tracing::info!(
            version = inner.session.version,
            ttl_ms,
            "session locked"
        );
        (true, inner.session.clone())
    }

    /// Release a session lock. Only the holder connection can unlock.
    /// Returns the current session (with lock cleared if released).
    pub async fn unlock_session(
        &self,
        connection_id: &str,
    ) -> Session {
        let mut inner = self.inner.lock().await;
        let now = now_millis();

        if let Some(ref lock) = inner.lock {
            if lock.connection_id == connection_id {
                tracing::info!("session unlocked");
                inner.lock = None;

                inner.session.version += 1;
                inner.session.last_activity = now;
                inner.session.lock = None;
            } else {
                tracing::info!(
                    "session unlock ignored: not the holder"
                );
            }
        }

        let mut session = inner.session.clone();
        session.lock = inner.lock.as_ref().map(InternalLock::to_proto);
        session
    }

    /// Force-release a session lock regardless of holder.
    /// Returns the current session (with lock cleared).
    pub async fn force_unlock_session(&self) -> Session {
        let mut inner = self.inner.lock().await;
        let now = now_millis();

        if inner.lock.is_some() {
            tracing::info!("session force unlocked");
            inner.lock = None;

            inner.session.version += 1;
            inner.session.last_activity = now;
            inner.session.lock = None;
        }

        let mut session = inner.session.clone();
        session.lock = inner.lock.as_ref().map(InternalLock::to_proto);
        session
    }

    pub async fn add_watcher(
        &self,
        listener_id: String,
        tx: mpsc::Sender<Result<SessionWatchEvent, tonic::Status>>,
    ) {
        self.inner.lock().await.watchers.push(SessionWatcher {
            listener_id,
            tx,
        });
    }

    /// Atomically snapshot the current session and register the watcher under one lock,
    /// queueing the snapshot as the watcher's first event. Snapshotting and registering
    /// separately would lose any update that lands in between.
    pub async fn add_watcher_with_initial(
        &self,
        listener_id: String,
        tx: mpsc::Sender<Result<SessionWatchEvent, tonic::Status>>,
    ) {
        let mut inner = self.inner.lock().await;
        let mut session = inner.session.clone();
        session.lock = inner.lock.as_ref().map(InternalLock::to_proto);
        let initial = SessionWatchEvent {
            session: Some(session),
            sender_id: String::new(),
        };
        // The channel is freshly created by the caller, so Full is impossible; a Closed
        // receiver just means the client vanished — broadcast cleanup purges it later.
        let _ = tx.try_send(Ok(initial));
        inner.watchers.push(SessionWatcher { listener_id, tx });
    }

    pub async fn remove_watcher(&self, listener_id: &str) {
        self.inner
            .lock()
            .await
            .watchers
            .retain(|w| w.listener_id != listener_id);
    }

    pub async fn broadcast_update(
        &self,
        session: &Session,
        sender_id: &str,
    ) {
        let mut inner = self.inner.lock().await;
        let event = SessionWatchEvent {
            session: Some(session.clone()),
            sender_id: sender_id.to_string(),
        };

        // Send to all watchers except the sender; remove those with closed channels.
        // A Full channel only means the receiver is momentarily slow — keep the watcher
        // (the 15s heartbeat re-converges it once it drains). Dropping it here would
        // permanently and silently disconnect that window from session sync.
        inner.watchers.retain(|w| {
            if w.listener_id == sender_id {
                return true; // keep but don't send
            }
            match w.tx.try_send(Ok(event.clone())) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
    }

    /// Spawn a background task that broadcasts current session state to all watchers every 15s.
    /// Ensures clients eventually converge even if they miss a watch event.
    pub fn start_heartbeat(&self) {
        let store = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                let session = store.session().await;
                // Empty sender_id → sends to ALL watchers
                store.broadcast_update(&session, "").await;
            }
        });
    }

    /// Shutdown: end every watch, and kill all PTYs owned by this session.
    pub async fn shutdown(&self) {
        self.inner.lock().await.watchers.clear();
        self.pty_manager.shutdown().await;
    }

    /// Test helper: return the connection_id of the current lock holder.
    #[cfg(test)]
    pub(crate) async fn lock_holder(&self) -> Option<String> {
        self.inner.lock().await.lock.as_ref().map(|l| l.connection_id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_creates_session_with_id_and_version() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        let session = store.session().await;

        assert!(session.id.starts_with("session-"));
        assert_eq!(session.version, 1);
        assert!(session.created_at > 0);
        assert_eq!(session.workspace_refs.len(), 0);
        assert!(session.workspace_data_dir.ends_with(".treeterm/workspaces"));
        assert!(session.lock.is_none());
    }

    #[tokio::test]
    async fn update_session_increments_version() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (updated, accepted) = store.update_session(vec![], None, "window-a", "conn-a").await;
        assert!(accepted);
        assert_eq!(updated.version, 2);
    }

    #[tokio::test]
    async fn update_session_version_match_accepted() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (updated, accepted) = store.update_session(vec![], Some(1), "window-a", "conn-a").await;
        assert!(accepted);
        assert_eq!(updated.version, 2);
    }

    #[tokio::test]
    async fn update_session_version_mismatch_rejected() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (returned, accepted) = store.update_session(vec![], Some(999), "window-a", "conn-a").await;
        assert!(!accepted);
        assert_eq!(returned.version, 1); // unchanged
    }

    #[tokio::test]
    async fn update_stores_refs_verbatim() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        let refs = vec![
            WorkspaceRef { id: "ws-1".into(), path: "/a".into() },
            WorkspaceRef { id: "ws-2".into(), path: "/b".into() },
        ];

        let (updated, accepted) = store
            .update_session(refs.clone(), None, "window-a", "conn-a")
            .await;
        assert!(accepted);
        assert_eq!(updated.workspace_refs, refs);

        // Replacing the list stores the new list verbatim — no merging with the old one.
        let new_refs = vec![WorkspaceRef { id: "ws-2".into(), path: "/b-moved".into() }];
        let (updated, _) = store
            .update_session(new_refs.clone(), None, "window-a", "conn-a")
            .await;
        assert_eq!(updated.workspace_refs, new_refs);
    }

    #[tokio::test]
    async fn broadcast_sends_to_watchers_not_sender() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        let session = store.session().await;

        let (tx1, mut rx1) = mpsc::channel(16);
        let (tx2, mut rx2) = mpsc::channel(16);

        store.add_watcher("listener-1".into(), tx1).await;
        store.add_watcher("sender".into(), tx2).await;

        store.broadcast_update(&session, "sender").await;

        // listener-1 should receive
        assert!(rx1.try_recv().is_ok());

        // sender should NOT receive
        assert!(rx2.try_recv().is_err());
    }

    #[tokio::test]
    async fn remove_watcher_stops_delivery() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        let session = store.session().await;

        let (tx, mut rx) = mpsc::channel(16);
        store.add_watcher("listener".into(), tx).await;
        store.remove_watcher("listener").await;

        store.broadcast_update(&session, "other").await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn add_watcher_with_initial_sends_snapshot_then_updates_in_order() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        let (tx, mut rx) = mpsc::channel(16);

        store.add_watcher_with_initial("w".into(), tx).await;

        // The initial snapshot is already queued at registration time.
        let first = rx.try_recv().unwrap().unwrap();
        assert!(first.session.is_some());
        assert_eq!(first.sender_id, "");

        // A subsequent broadcast is delivered after the snapshot, never before.
        let session = store.session().await;
        store.broadcast_update(&session, "other").await;
        let second = rx.try_recv().unwrap().unwrap();
        assert_eq!(second.sender_id, "other");
    }

    #[tokio::test]
    async fn broadcast_keeps_watcher_when_channel_full() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        let session = store.session().await;

        // Capacity-1 channel: the first broadcast fills it, the second hits Full.
        let (tx, mut rx) = mpsc::channel(1);
        store.add_watcher("slow".into(), tx).await;

        store.broadcast_update(&session, "other").await; // fills the channel
        store.broadcast_update(&session, "other").await; // Full — must NOT drop the watcher

        // Drain, then broadcast again: a retained watcher receives it.
        assert!(rx.try_recv().is_ok());
        store.broadcast_update(&session, "other").await;
        assert!(rx.try_recv().is_ok());
    }

    #[tokio::test]
    async fn broadcast_removes_watcher_when_channel_closed() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        let session = store.session().await;

        let (tx, rx) = mpsc::channel(16);
        store.add_watcher("gone".into(), tx).await;
        drop(rx);

        store.broadcast_update(&session, "other").await;

        // The closed watcher was removed: a fresh watcher still receives broadcasts
        // and the dead one no longer occupies the list.
        let (tx2, mut rx2) = mpsc::channel(16);
        store.add_watcher("alive".into(), tx2).await;
        store.broadcast_update(&session, "other").await;
        assert!(rx2.try_recv().is_ok());
        assert_eq!(store.inner.lock().await.watchers.len(), 1);
    }

    #[tokio::test]
    async fn pty_manager_accessible() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        // PtyManager should be functional
        let sessions = store.pty_manager().list_sessions().await;
        assert!(sessions.is_empty());
    }

    // ---- Lock tests ----

    #[tokio::test]
    async fn lock_acquires_when_unlocked() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (acquired, session) = store.lock_session("conn-a".into(), 60000).await;
        assert!(acquired);
        assert!(session.lock.is_some());
        let lock = session.lock.unwrap();
        assert!(lock.expires_at > lock.acquired_at);
        assert_eq!(store.lock_holder().await, Some("conn-a".into()));
    }

    #[tokio::test]
    async fn lock_rejects_when_held_by_other() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (acquired, _) = store.lock_session("conn-a".into(), 60000).await;
        assert!(acquired);

        let (acquired, session) = store.lock_session("conn-b".into(), 60000).await;
        assert!(!acquired);
        assert!(session.lock.is_some());
        assert_eq!(store.lock_holder().await, Some("conn-a".into()));
    }

    #[tokio::test]
    async fn lock_reacquire_by_same_holder() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (acquired, session1) = store.lock_session("conn-a".into(), 10000).await;
        assert!(acquired);
        let first_expires = session1.lock.unwrap().expires_at;

        // Re-acquire with longer TTL refreshes the lock
        let (acquired, session2) = store.lock_session("conn-a".into(), 60000).await;
        assert!(acquired);
        let second_expires = session2.lock.unwrap().expires_at;
        assert!(second_expires > first_expires);
    }

    #[tokio::test]
    async fn lock_succeeds_when_expired() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        // Lock with 0ms TTL (immediately expired)
        let (acquired, _) = store.lock_session("conn-a".into(), 0).await;
        assert!(acquired);

        // Another connection can now acquire
        let (acquired, _) = store.lock_session("conn-b".into(), 60000).await;
        assert!(acquired);
        assert_eq!(store.lock_holder().await, Some("conn-b".into()));
    }

    #[tokio::test]
    async fn lock_increments_version() {
        let store = SessionStore::new(crate::paths::workspaces_dir());
        let session_before = store.session().await;

        let (acquired, session_after) = store.lock_session("conn-a".into(), 60000).await;
        assert!(acquired);
        assert_eq!(session_after.version, session_before.version + 1);
    }

    #[tokio::test]
    async fn update_rejects_when_locked_by_other() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (acquired, _) = store.lock_session("conn-a".into(), 60000).await;
        assert!(acquired);

        // Different connection tries to update — rejected
        let (_, accepted) = store
            .update_session(vec![], None, "window-b", "conn-b")
            .await;
        assert!(!accepted);
    }

    #[tokio::test]
    async fn update_accepts_for_lock_holder() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (acquired, session) = store.lock_session("conn-a".into(), 60000).await;
        assert!(acquired);

        // Same connection can update
        let (updated, accepted) = store
            .update_session(vec![], Some(session.version), "window-a", "conn-a")
            .await;
        assert!(accepted);
        assert_eq!(updated.version, session.version + 1);
    }

    #[tokio::test]
    async fn update_skips_version_check_for_holder() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (acquired, _) = store.lock_session("conn-a".into(), 60000).await;
        assert!(acquired);

        // Holder sends wrong expected_version — still accepted because version check is skipped
        let (_, accepted) = store
            .update_session(vec![], Some(999), "window-a", "conn-a")
            .await;
        assert!(accepted);
    }

    #[tokio::test]
    async fn unlock_releases_lock() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        store.lock_session("conn-a".into(), 60000).await;
        let session = store.unlock_session("conn-a").await;
        assert!(session.lock.is_none());

        // Other connection can now update
        let (_, accepted) = store
            .update_session(vec![], Some(session.version), "window-b", "conn-b")
            .await;
        assert!(accepted);
    }

    #[tokio::test]
    async fn unlock_noop_for_non_holder() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        store.lock_session("conn-a".into(), 60000).await;
        let session = store.unlock_session("conn-b").await;
        // Lock still held
        assert!(session.lock.is_some());
        assert_eq!(store.lock_holder().await, Some("conn-a".into()));
    }

    #[tokio::test]
    async fn unlock_increments_version() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        let (_, lock_session) = store.lock_session("conn-a".into(), 60000).await;
        let session = store.unlock_session("conn-a").await;
        assert_eq!(session.version, lock_session.version + 1);
    }

    #[tokio::test]
    async fn session_snapshot_includes_lock_state() {
        let store = SessionStore::new(crate::paths::workspaces_dir());

        store.lock_session("conn-a".into(), 60000).await;
        let session = store.session().await;
        assert!(session.lock.is_some());
        assert_eq!(store.lock_holder().await, Some("conn-a".into()));

        store.unlock_session("conn-a").await;
        let session = store.session().await;
        assert!(session.lock.is_none());
    }
}
