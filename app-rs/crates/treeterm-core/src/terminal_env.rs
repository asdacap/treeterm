//! The environment a terminal's programs see: TreeTerm's terminal, not the one the app (and
//! so the daemon it starts) was launched from.

use std::collections::HashMap;

/// Variables that name the terminal, multiplexer pane or AI agent session a process runs in.
/// A daemon outlives all of those, and every shell it starts inherits its environment, so it
/// is started without them: a shell is no pane of theirs, nor a child of that agent (whose
/// tokens would go along).
pub const LAUNCHER_VARIABLES: [&str; 27] = [
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "WEZTERM_PANE",
    "KITTY_WINDOW_ID",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
    "AI_AGENT",
    "CODEX_THREAD_ID",
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
];

/// What every PTY's environment says of its terminal, under `env` (which a caller sets on
/// purpose). Also over ssh, where `COLORTERM` is not passed on and programs would fall back
/// to 256 colours.
pub fn with_terminal_identity(env: HashMap<String, String>) -> HashMap<String, String> {
    let identity = [
        ("COLORTERM", "truecolor"),
        ("TERM_PROGRAM", "treeterm"),
        ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
    ];
    let mut all: HashMap<String, String> =
        identity.into_iter().map(|(key, value)| (key.to_owned(), value.to_owned())).collect();
    all.extend(env);
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_callers_variables_win_over_the_terminals_own() {
        let env = with_terminal_identity(HashMap::from([
            ("COLORTERM".to_owned(), "no".to_owned()),
            ("OTHER".to_owned(), "1".to_owned()),
        ]));
        assert_eq!(env["COLORTERM"], "no");
        assert_eq!(env["OTHER"], "1");
        assert_eq!(env["TERM_PROGRAM"], "treeterm");
        assert_eq!(env["TERM_PROGRAM_VERSION"], env!("CARGO_PKG_VERSION"));
    }
}
