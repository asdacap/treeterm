//! Answers `treeterm agent` while the app runs ([`treeterm_model::control`]).

use std::path::PathBuf;

use futures::StreamExt as _;
use gpui_kit::{App, AsyncApp, Entity};
use treeterm_core::control_socket::{self, BindError, Call};
use treeterm_core::rt::Rt;
use treeterm_model::app_store::AppStore;

/// Listen on `path`. An app that cannot (another one does) goes on without.
pub fn start(path: PathBuf, store: Entity<AppStore>, rt: &Rt, cx: &mut App) {
    let bound = rt.run(async move {
        let listener = control_socket::bind(&path).await?;
        tracing::info!(?path, "control socket listening");
        Ok::<_, BindError>(control_socket::calls(listener))
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let mut calls = match bound.await {
            Ok(Ok(calls)) => calls,
            Ok(Err(error)) => return tracing::warn!(%error, "`treeterm agent` is not answered"),
            Err(error) => return tracing::warn!(%error, "`treeterm agent` is not answered"),
        };
        while let Some(Call { request, reply }) = calls.next().await {
            let answer = cx.update(|cx| treeterm_model::control::answer(&store, &request, cx));
            // On its own: a wait must not hold up the next call.
            cx.spawn(async move |_| {
                if reply.send(answer.await.to_string()).is_err() {
                    tracing::debug!("the caller stopped waiting");
                }
            })
            .detach();
        }
    })
    .detach();
}
