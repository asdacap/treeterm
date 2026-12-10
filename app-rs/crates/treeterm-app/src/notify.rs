//! Desktop notifications of workspaces that need the user.

use gpui_kit::SystemNotification;
use treeterm_core::activity::ActivityState;
use treeterm_core::connection::ConnectionId;

/// Between a tag's connection and workspace: in neither id.
const SEPARATOR: char = '\n';

/// What the system knows a workspace's notification by: a new one replaces the last.
pub fn tag(connection: &ConnectionId, workspace: &str) -> String {
    format!("{connection}{SEPARATOR}{workspace}")
}

/// The connection and workspace of a [`tag`].
pub fn parse_tag(tag: &str) -> Option<(ConnectionId, String)> {
    let (connection, workspace) = tag.split_once(SEPARATOR)?;
    Some((ConnectionId::new(connection), workspace.to_owned()))
}

/// `workspace` (named `name`, in `session`) stopped working and is in `state`.
pub fn attention(
    connection: &ConnectionId,
    workspace: &str,
    name: &str,
    session: &str,
    state: ActivityState,
) -> SystemNotification {
    SystemNotification {
        tag: tag(connection, workspace).into(),
        title: name.to_owned().into(),
        body: format!("{} · {session}", state.title()).into(),
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notification_names_its_workspace_and_leads_back_to_it() {
        let id = ConnectionId::new("ssh:me@box:22/x");
        let shown = attention(
            &id,
            "ws-1",
            "Fix login",
            "box",
            ActivityState::UserInputRequired,
        );
        assert_eq!(
            (shown.title.as_ref(), shown.body.as_ref()),
            ("Fix login", "Input required · box")
        );
        assert_eq!(parse_tag(&shown.tag), Some((id, "ws-1".to_owned())));
        assert_eq!(parse_tag("somebody else's"), None);
    }
}
