//! Going to the next workspace that needs the user, across every session.

use gpui_kit::{App, Entity};
use treeterm_core::connection::ConnectionId;

use crate::session_store::SessionStore;
use crate::workspace_store::NeedsUser;

/// A workspace to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub connection: ConnectionId,
    pub workspace: String,
    pub needs: NeedsUser,
}

/// The next workspace below `shown` in the sidebar, and round to the top, that waits for the
/// user or is unread. `sessions` in sidebar order. Never `shown` itself.
pub fn next_place(
    sessions: &[(ConnectionId, Entity<SessionStore>)],
    shown: Option<(&ConnectionId, &str)>,
    cx: &App,
) -> Option<Place> {
    let rows: Vec<(&ConnectionId, &Entity<SessionStore>, String)> = sessions
        .iter()
        .flat_map(|(id, session)| {
            let rows = session.read(cx).tree_rows(&Default::default(), cx);
            rows.into_iter().map(move |row| (id, session, row.id))
        })
        .collect();
    let at = shown.and_then(|(id, workspace)| {
        rows.iter()
            .position(|row| row.0 == id && row.2 == workspace)
    });
    // From the one below `shown`, leaving that out; everything when none is shown.
    let (start, count) = at.map_or((0, rows.len()), |at| (at + 1, rows.len() - 1));
    rows.iter()
        .cycle()
        .skip(start)
        .take(count)
        .find_map(|(id, session, workspace)| {
            let needs = session
                .read(cx)
                .workspace_store(workspace)?
                .read(cx)
                .needs_user()?;
            Some(Place {
                connection: (*id).clone(),
                workspace: workspace.clone(),
                needs,
            })
        })
}
