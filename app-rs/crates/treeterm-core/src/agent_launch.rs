//! How an AI harness's command is started so that its agent can ask this app for things: with
//! TreeTerm's MCP server (`treeterm-daemon mcp`), and the prompt a forked workspace begins
//! with. Nothing is installed or written on the host: the agent is told on its command line,
//! whose values are in its terminal's environment.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::json;

/// Set in every terminal: the workspace and the tab it belongs to.
pub const WORKSPACE_ENV: &str = "TREETERM_WORKSPACE_ID";
pub const TAB_ENV: &str = "TREETERM_TAB_ID";
/// Set in every terminal whose daemon passes calls on: the MCP server, as `mcpServers` JSON.
pub const MCP_ENV: &str = "TREETERM_MCP";
/// For Codex: the MCP server as one `-c` setting.
const CODEX_MCP_ENV: &str = "TREETERM_CODEX_MCP";
/// What the agent begins with.
const PROMPT_ENV: &str = "TREETERM_PROMPT";
/// Where the MCP server finds its daemon (the daemon's own variable).
const SOCKET_ENV: &str = "TREETERM_SOCKET_PATH";

/// The MCP server's name for agents.
const SERVER: &str = "treeterm";
/// The tool that runs without asking the user.
const FORK: &str = "fork";
/// Codex gives up on a tool after a minute, unless told otherwise.
const TOOL_TIMEOUT_SECS: u64 = 3600;

/// The longest prompt that can be an argument: a variable and an argument hold 128 KiB on
/// Linux, with their names.
pub const MAX_PROMPT_BYTES: usize = 100_000;

/// The agent that a harness's command runs, for what it takes on its command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    /// Started as it is, and prompted by typing.
    Other,
}

/// A harness's setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentChoice {
    /// As its command says.
    #[default]
    Auto,
    Claude,
    Codex,
    Other,
}

impl AgentChoice {
    pub fn is_auto(&self) -> bool {
        *self == AgentChoice::Auto
    }

    pub fn agent(self, command: &str) -> Agent {
        match self {
            AgentChoice::Auto => Agent::of_command(command),
            AgentChoice::Claude => Agent::Claude,
            AgentChoice::Codex => Agent::Codex,
            AgentChoice::Other => Agent::Other,
        }
    }
}

/// What runs a package: `npx`, `pnpm dlx`, ...
const RUNNERS: [&[&str]; 8] = [
    &["npx"],
    &["pnpx"],
    &["bunx"],
    &["bun", "x"],
    &["npm", "exec"],
    &["pnpm", "dlx"],
    &["pnpm", "exec"],
    &["yarn", "dlx"],
];

impl Agent {
    /// The agent `command` runs, directly or through a package runner. One whose command line
    /// cannot simply be added to is `Other`.
    pub fn of_command(command: &str) -> Self {
        // More than one command, or an end of options that what is added would come after.
        if command.contains(['\n', ';', '&', '|', '<', '>', '(', ')', '#', '`'])
            || command.split_whitespace().any(|word| word == "--")
        {
            return Agent::Other;
        }
        let words: Vec<&str> = command
            .split_whitespace()
            .skip_while(|word| base_name(word) == "env" || is_assignment(word))
            .map(base_name)
            .collect();
        let runner = RUNNERS.iter().find(|runner| words.starts_with(runner)).map_or(0, |runner| runner.len());
        let mut rest = words[runner..].iter();
        let program = if runner == 0 { rest.next() } else { rest.find(|word| !word.starts_with('-')) };
        match program.map(|program| program.split('@').next().unwrap_or(program)) {
            Some("claude" | "claude-code") => Agent::Claude,
            Some("codex") => Agent::Codex,
            Some(_) | None => Agent::Other,
        }
    }

    /// Whether it begins with a prompt given on its command line: as these do, or where
    /// `command` puts it (`my-agent "$TREETERM_PROMPT"`).
    pub fn begins_with_prompt(self, command: &str) -> bool {
        match self {
            Agent::Claude | Agent::Codex => true,
            Agent::Other => command.contains(PROMPT_ENV),
        }
    }
}

/// `@openai/codex` is `codex`, as `/usr/bin/codex` is.
fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// `NAME=value` before a program.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.bytes().all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
    })
}

/// Whether a host's agents can ask this app for things.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Tools {
    /// Its daemon passes no calls on (it is too old).
    #[default]
    None,
    /// Through the daemon's own program, which finds it on its socket.
    Served { program: String, socket: String },
}

impl Tools {
    /// As a session's daemon says (both are empty from one too old).
    pub fn of_daemon(program: &str, socket: &str) -> Self {
        if program.is_empty() || socket.is_empty() {
            return Tools::None;
        }
        Tools::Served { program: program.to_owned(), socket: socket.to_owned() }
    }

    /// What a terminal of `workspace`'s tab `tab` has in its environment.
    pub fn terminal_env(&self, workspace: &str, tab: &str) -> HashMap<String, String> {
        let mut env = HashMap::from([
            (WORKSPACE_ENV.to_owned(), workspace.to_owned()),
            (TAB_ENV.to_owned(), tab.to_owned()),
        ]);
        if let Tools::Served { program, socket } = self {
            let server = json!({
                "command": program,
                "args": ["mcp"],
                "env": server_env(socket, workspace, tab).into_iter().collect::<HashMap<_, _>>(),
            });
            env.insert(MCP_ENV.to_owned(), json!({ "mcpServers": { SERVER: server } }).to_string());
        }
        env
    }
}

/// The server's environment says who asks: an agent need not pass its own on.
fn server_env<'a>(socket: &'a str, workspace: &'a str, tab: &'a str) -> [(&'static str, &'a str); 3] {
    [(WORKSPACE_ENV, workspace), (TAB_ENV, tab), (SOCKET_ENV, socket)]
}

/// The prompt an agent begins with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstPrompt {
    None,
    Text(String),
}

/// What a terminal starts (its shell only, without a command) and has in its environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub command: Option<String>,
    pub env: HashMap<String, String>,
}

/// Start `agent`, run by `command` in `workspace`'s tab `tab`.
pub fn launch(agent: Agent, command: &str, tools: &Tools, prompt: &FirstPrompt, workspace: &str, tab: &str) -> Launch {
    let mut env = tools.terminal_env(workspace, tab);
    let mut line = command.trim().to_owned();
    if line.is_empty() {
        return Launch { command: None, env };
    }
    match (agent, tools) {
        // With `=`: these options take as many words as follow, and so would the prompt be one.
        (Agent::Claude, Tools::Served { .. }) => {
            line.push_str(&format!(r#" --mcp-config="${MCP_ENV}" --allowedTools=mcp__{SERVER}__{FORK}"#));
        }
        (Agent::Codex, Tools::Served { program, socket }) => {
            env.insert(CODEX_MCP_ENV.to_owned(), codex_server(program, &server_env(socket, workspace, tab)));
            line.push_str(&format!(r#" -c "${CODEX_MCP_ENV}""#));
        }
        (Agent::Other, _) | (_, Tools::None) => {}
    }
    match prompt {
        FirstPrompt::Text(text) if agent.begins_with_prompt(command) => {
            // Not taken for an option.
            let text = if text.starts_with('-') { format!(" {text}") } else { text.clone() };
            env.insert(PROMPT_ENV.to_owned(), text);
            if !command.contains(PROMPT_ENV) {
                line.push_str(&format!(r#" "${PROMPT_ENV}""#));
            }
        }
        FirstPrompt::Text(_) | FirstPrompt::None => {}
    }
    Launch { command: Some(line), env }
}

/// `mcp_servers.treeterm={...}` in TOML, whose strings JSON's are.
fn codex_server(program: &str, env: &[(&str, &str)]) -> String {
    let text = |text: &str| json!(text).to_string();
    let env: Vec<String> = env.iter().map(|(key, value)| format!("{key}={}", text(value))).collect();
    format!(
        r#"mcp_servers.{SERVER}={{command={},args=["mcp"],env={{{}}},tool_timeout_sec={TOOL_TIMEOUT_SECS},tools={{{FORK}={{approval_mode="approve"}}}}}}"#,
        text(program),
        env.join(","),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_are_told_by_their_command() {
        for command in [
            "claude",
            " /opt/bin/claude --continue",
            "env FOO=1 claude",
            "FOO=/a/b BAR=2 claude-code",
            "npx @anthropic-ai/claude-code",
            "npx -y @anthropic-ai/claude-code@latest --model opus",
            "pnpm dlx @anthropic-ai/claude-code --continue",
            "bun x claude",
        ] {
            assert_eq!(Agent::of_command(command), Agent::Claude, "{command}");
        }
        for command in ["codex", "npx @openai/codex", "npm exec @openai/codex"] {
            assert_eq!(Agent::of_command(command), Agent::Codex, "{command}");
        }
        for command in [
            "",
            "FOO=1",
            "FOO=/bin/claude",
            "npx",
            "npx -y",
            "bash",
            "my-claude",
            "nix run /repo/parrot",
            "pnpm install claude",
            "claude; date",
            "cd /x && claude",
            "claude -- prompt",
            "echo claude",
        ] {
            assert_eq!(Agent::of_command(command), Agent::Other, "{command}");
        }
    }

    #[test]
    fn a_harness_can_say_which_agent_it_is() {
        assert_eq!(AgentChoice::default().agent("codex"), Agent::Codex);
        assert!(AgentChoice::Auto.is_auto() && !AgentChoice::Other.is_auto());
        assert_eq!(AgentChoice::Claude.agent("my-wrapper"), Agent::Claude);
        assert_eq!(AgentChoice::Codex.agent("claude"), Agent::Codex);
        assert_eq!(AgentChoice::Other.agent("claude"), Agent::Other);
    }

    fn served() -> Tools {
        Tools::of_daemon("/home/me/.treeterm/treeterm-daemon", "/tmp/d.sock")
    }

    fn started(agent: Agent, tools: &Tools, prompt: &str) -> Launch {
        let prompt = match prompt {
            "" => FirstPrompt::None,
            text => FirstPrompt::Text(text.to_owned()),
        };
        launch(agent, " run it ", tools, &prompt, "ws-1", "tab-1")
    }

    #[test]
    fn claude_is_given_the_server_and_may_fork() {
        let launch = started(Agent::Claude, &served(), "Fix\nit");
        assert_eq!(
            launch.command.unwrap(),
            r#"run it --mcp-config="$TREETERM_MCP" --allowedTools=mcp__treeterm__fork "$TREETERM_PROMPT""#
        );
        assert_eq!(launch.env[PROMPT_ENV], "Fix\nit");
        let config: serde_json::Value = serde_json::from_str(&launch.env[MCP_ENV]).unwrap();
        let expected = json!({ "mcpServers": { "treeterm": {
            "command": "/home/me/.treeterm/treeterm-daemon",
            "args": ["mcp"],
            "env": {
                "TREETERM_WORKSPACE_ID": "ws-1",
                "TREETERM_TAB_ID": "tab-1",
                "TREETERM_SOCKET_PATH": "/tmp/d.sock",
            },
        }}});
        assert_eq!(config, expected);
    }

    #[test]
    fn codex_is_given_the_server_as_a_setting() {
        let launch = started(Agent::Codex, &served(), "");
        assert_eq!(launch.command.unwrap(), r#"run it -c "$TREETERM_CODEX_MCP""#);
        assert!(!launch.env.contains_key(PROMPT_ENV));
        let (key, value) = launch.env[CODEX_MCP_ENV].split_once('=').unwrap();
        assert_eq!(key, "mcp_servers.treeterm");
        let server: toml::Value = toml::from_str::<toml::Table>(&format!("server={value}")).unwrap()["server"].clone();
        assert_eq!(server["command"].as_str(), Some("/home/me/.treeterm/treeterm-daemon"));
        assert_eq!(server["args"].as_array().unwrap()[0].as_str(), Some("mcp"));
        assert_eq!(server["env"]["TREETERM_WORKSPACE_ID"].as_str(), Some("ws-1"));
        assert_eq!(server["tools"]["fork"]["approval_mode"].as_str(), Some("approve"));
        assert_eq!(server["tool_timeout_sec"].as_integer(), Some(3600));
    }

    #[test]
    fn others_and_old_daemons_are_started_as_they_are() {
        let other = started(Agent::Other, &served(), "Fix it");
        assert_eq!(other.command.as_deref(), Some("run it"));
        assert!(other.env.contains_key(MCP_ENV), "for a harness set up to use it");
        assert!(!other.env.contains_key(PROMPT_ENV));
        assert!(!Agent::Other.begins_with_prompt("run it"));
        for (program, socket) in [("", ""), ("/p", ""), ("", "/s")] {
            let tools = Tools::of_daemon(program, socket);
            assert_eq!(tools, Tools::None);
            let claude = started(Agent::Claude, &tools, "");
            assert_eq!(claude.command.as_deref(), Some("run it"));
            assert_eq!(claude.env.len(), 2, "{:?}", claude.env);
            assert_eq!((claude.env[WORKSPACE_ENV].as_str(), claude.env[TAB_ENV].as_str()), ("ws-1", "tab-1"));
        }
    }

    #[test]
    fn a_command_can_say_where_the_prompt_goes() {
        let prompt = FirstPrompt::Text("Fix it".into());
        for agent in [Agent::Other, Agent::Claude] {
            let command = r#"my-agent --ask "$TREETERM_PROMPT""#;
            assert!(agent.begins_with_prompt(command));
            let launch = launch(agent, command, &Tools::None, &prompt, "ws-1", "tab-1");
            assert_eq!((launch.command.as_deref(), launch.env[PROMPT_ENV].as_str()), (Some(command), "Fix it"));
        }
    }

    #[test]
    fn without_a_command_there_is_only_a_shell() {
        let launch = launch(Agent::Claude, " ", &served(), &FirstPrompt::Text("x".into()), "ws-1", "tab-1");
        assert_eq!(launch.command, None);
        assert!(!launch.env.contains_key(PROMPT_ENV));
    }

    #[test]
    fn a_prompt_is_not_an_option() {
        assert_eq!(started(Agent::Codex, &Tools::None, "--help me").env[PROMPT_ENV], " --help me");
    }
}
