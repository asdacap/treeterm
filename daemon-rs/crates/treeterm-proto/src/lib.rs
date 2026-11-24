pub mod treeterm {
    tonic::include_proto!("treeterm");
}

/// See `DaemonInfo.protocol_generation`.
pub const PROTOCOL_GENERATION: u32 = 1;

/// Variables that name the terminal, multiplexer pane or AI agent session a process runs in.
/// A daemon outlives all of those, and every shell and command it starts inherits its
/// environment, so it runs without them: a shell is no pane of theirs, nor a child of that
/// agent (whose tokens would go along).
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
