//! Whether a connection's daemon is the build this app ships, and replacing it in place by
//! that: its terminals go on, the connection drops and comes back.

use std::time::Duration;

use gpui_kit::{Context, Task};
use treeterm_core::connection::{DaemonUpdate, UpdateError};
use treeterm_core::rt::Fut;

/// How long a daemon that took an update has to come back.
pub const RETURN_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    /// Not connected yet.
    Unknown,
    Checking,
    /// Why it cannot be told.
    CheckFailed(String),
    Current,
    Available,
    /// From before daemons could be replaced in place: a refresh, which ends its terminals.
    NotInPlace,
    Updating,
    UpdateFailed(String),
}

impl UpdateState {
    /// What the session pane says of the daemon.
    pub fn line(&self) -> String {
        match self {
            UpdateState::Unknown => "Daemon: not connected".to_owned(),
            UpdateState::Checking => "Daemon: checking...".to_owned(),
            UpdateState::CheckFailed(error) => {
                format!("Daemon: cannot tell whether it is this app's build: {error}")
            }
            UpdateState::Current => "Daemon: up to date".to_owned(),
            UpdateState::Available => "Daemon: another build than this app's".to_owned(),
            UpdateState::NotInPlace => {
                "Daemon: too old to be updated in place (updating it once ends its terminals)"
                    .to_owned()
            }
            UpdateState::Updating => "Daemon: updating...".to_owned(),
            UpdateState::UpdateFailed(error) => format!("Daemon: not updated: {error}"),
        }
    }

    /// Whether to offer an update in place.
    pub fn can_update(&self) -> bool {
        match self {
            UpdateState::Available | UpdateState::UpdateFailed(_) => true,
            UpdateState::Unknown
            | UpdateState::Checking
            | UpdateState::CheckFailed(_)
            | UpdateState::Current
            | UpdateState::NotInPlace
            | UpdateState::Updating => false,
        }
    }
}

pub struct DaemonUpdateModel {
    state: UpdateState,
    /// The check or the update under way.
    task: Option<Task<()>>,
}

impl Default for DaemonUpdateModel {
    fn default() -> Self {
        Self {
            state: UpdateState::Unknown,
            task: None,
        }
    }
}

impl DaemonUpdateModel {
    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    /// The daemon is connected, for the first time or again: `check` tells what it is.
    pub fn connected(
        &mut self,
        check: Fut<Result<DaemonUpdate, UpdateError>>,
        cx: &mut Context<Self>,
    ) {
        let updating = self.state == UpdateState::Updating;
        if !updating {
            self.set(UpdateState::Checking, cx);
        }
        self.task = Some(cx.spawn(async move |this, cx| {
            let checked = flat(check).await;
            let state = match (checked, updating) {
                (Ok(DaemonUpdate::Current), _) => UpdateState::Current,
                (Ok(DaemonUpdate::Available), false) => UpdateState::Available,
                (Ok(DaemonUpdate::NotInPlace), false) => UpdateState::NotInPlace,
                (Ok(DaemonUpdate::Available | DaemonUpdate::NotInPlace), true) => {
                    UpdateState::UpdateFailed(
                        "The daemon was not replaced: its log says why".to_owned(),
                    )
                }
                (Err(error), _) => UpdateState::CheckFailed(error),
            };
            match this.update(cx, |model, cx| model.set(state, cx)) {
                Ok(()) | Err(_) => {} // Err: disconnected
            }
        }));
    }

    /// Run `update`, unless one runs.
    pub fn start(&mut self, update: Fut<Result<(), UpdateError>>, cx: &mut Context<Self>) {
        if self.state == UpdateState::Updating {
            return;
        }
        self.set(UpdateState::Updating, cx);
        let executor = cx.background_executor().clone();
        // Dropped once the daemon is back ([`Self::connected`]).
        self.task = Some(cx.spawn(async move |this, cx| {
            let failed = match flat(update).await {
                Ok(()) => {
                    executor.timer(RETURN_TIMEOUT).await;
                    "The daemon took the update but did not come back in time".to_owned()
                }
                Err(error) => error,
            };
            match this.update(cx, |model, cx| {
                model.set(UpdateState::UpdateFailed(failed), cx)
            }) {
                Ok(()) | Err(_) => {} // Err: disconnected
            }
        }));
    }

    fn set(&mut self, state: UpdateState, cx: &mut Context<Self>) {
        match &state {
            UpdateState::CheckFailed(error) | UpdateState::UpdateFailed(error) => {
                tracing::warn!(%error, "daemon update");
            }
            UpdateState::Unknown
            | UpdateState::Checking
            | UpdateState::Current
            | UpdateState::Available
            | UpdateState::NotInPlace
            | UpdateState::Updating => {}
        }
        self.state = state;
        cx.notify();
    }
}

async fn flat<T>(call: Fut<Result<T, UpdateError>>) -> Result<T, String> {
    match call.await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.to_string()),
        Err(lost) => Err(lost.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{AppContext as _, Entity, TestAppContext};
    use treeterm_core::rt::Rt;

    struct Harness {
        _tokio: tokio::runtime::Runtime,
        rt: Rt,
        model: Entity<DaemonUpdateModel>,
    }

    fn harness(cx: &mut TestAppContext) -> Harness {
        cx.executor().allow_parking();
        let tokio = tokio::runtime::Runtime::new().unwrap();
        let rt = Rt::new(tokio.handle().clone());
        Harness {
            _tokio: tokio,
            rt,
            model: cx.new(|_| DaemonUpdateModel::default()),
        }
    }

    impl Harness {
        fn connected(&self, cx: &mut TestAppContext, result: Result<DaemonUpdate, UpdateError>) {
            let check = self.rt.run(async move { result });
            self.model.update(cx, |m, cx| m.connected(check, cx));
        }

        fn start(&self, cx: &mut TestAppContext, result: Result<(), UpdateError>) {
            let update = self.rt.run(async move { result });
            self.model.update(cx, |m, cx| m.start(update, cx));
        }

        fn becomes(&self, cx: &mut TestAppContext, expected: UpdateState) {
            for _ in 0..500 {
                cx.run_until_parked();
                if self.model.read_with(cx, |m, _| *m.state() == expected) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!(
                "{:?}, not {expected:?}",
                self.model.read_with(cx, |m, _| m.state().clone())
            );
        }
    }

    fn unknown_host() -> UpdateError {
        UpdateError::UnknownHost
    }

    #[test]
    fn an_update_is_offered_where_it_can_be_made() {
        for (state, offered) in [
            (UpdateState::Unknown, false),
            (UpdateState::Checking, false),
            (UpdateState::CheckFailed("why".into()), false),
            (UpdateState::Current, false),
            (UpdateState::Available, true),
            (UpdateState::NotInPlace, false),
            (UpdateState::Updating, false),
            (UpdateState::UpdateFailed("why".into()), true),
        ] {
            assert_eq!(state.can_update(), offered, "{state:?}");
            assert!(state.line().starts_with("Daemon: "));
        }
        assert!(
            UpdateState::UpdateFailed("why".into())
                .line()
                .ends_with("why")
        );
    }

    #[gpui_kit::test]
    fn a_connected_daemon_is_checked(cx: &mut TestAppContext) {
        let h = harness(cx);
        h.becomes(cx, UpdateState::Unknown);
        for (found, state) in [
            (Ok(DaemonUpdate::Current), UpdateState::Current),
            (Ok(DaemonUpdate::Available), UpdateState::Available),
            (Ok(DaemonUpdate::NotInPlace), UpdateState::NotInPlace),
            (
                Err(unknown_host()),
                UpdateState::CheckFailed(unknown_host().to_string()),
            ),
        ] {
            h.connected(cx, found);
            assert_eq!(
                h.model.read_with(cx, |m, _| m.state().clone()),
                UpdateState::Checking
            );
            h.becomes(cx, state);
        }
    }

    #[gpui_kit::test]
    fn an_update_is_done_once_the_daemon_is_back_as_the_shipped_build(cx: &mut TestAppContext) {
        let h = harness(cx);
        h.start(cx, Ok(()));
        h.start(cx, Err(unknown_host())); // one at a time
        cx.run_until_parked();
        h.becomes(cx, UpdateState::Updating);
        h.connected(cx, Ok(DaemonUpdate::Current));
        h.becomes(cx, UpdateState::Current);
        // The timeout went with it.
        cx.executor().advance_clock(RETURN_TIMEOUT * 2);
        h.becomes(cx, UpdateState::Current);
    }

    #[gpui_kit::test]
    fn a_failed_update_says_why_and_can_be_tried_again(cx: &mut TestAppContext) {
        let h = harness(cx);
        h.start(cx, Err(unknown_host()));
        h.becomes(cx, UpdateState::UpdateFailed(unknown_host().to_string()));
        // Back as it was.
        h.start(cx, Ok(()));
        h.becomes(cx, UpdateState::Updating);
        h.connected(cx, Ok(DaemonUpdate::Available));
        h.becomes(
            cx,
            UpdateState::UpdateFailed("The daemon was not replaced: its log says why".to_owned()),
        );
        // Not back at all.
        h.start(cx, Ok(()));
        h.becomes(cx, UpdateState::Updating);
        let late = UpdateState::UpdateFailed(
            "The daemon took the update but did not come back in time".to_owned(),
        );
        for _ in 0..200 {
            cx.run_until_parked();
            cx.executor().advance_clock(RETURN_TIMEOUT);
            std::thread::sleep(Duration::from_millis(5));
            if h.model.read_with(cx, |m, _| *m.state() == late) {
                return;
            }
        }
        panic!("{:?}", h.model.read_with(cx, |m, _| m.state().clone()));
    }
}
