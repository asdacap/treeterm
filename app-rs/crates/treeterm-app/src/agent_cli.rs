//! `treeterm agent`: ask the running app about its workspaces' agents ([`control`]).

use std::path::PathBuf;

use serde_json::Value;
use treeterm_core::control_socket::{self, APP_SOCKET_ENV, WORKSPACE_ENV};
use treeterm_model::control::{Branch, FirstPrompt, Request, Then};

pub const USAGE: &str = "Usage: treeterm agent <command>

Commands:
  list                                    Every workspace and its agent's state, as JSON
  fork [--branch <name>] [--prompt <text>]
                                          Create a child workspace (of --workspace), and prompt
                                          its agent once it is ready
  prompt <workspace> <text> [--wait] [--timeout <seconds>]
                                          Type a prompt into a workspace's agent
  wait <workspace> [--timeout <seconds>]  Until a workspace's agent is not working
  read <workspace> [--lines <count>]      The last lines of an agent's screen

Options:
  --workspace <id>      fork: the parent (default: the workspace this terminal belongs to)
  --timeout <seconds>   Default 600
  --lines <count>       Default 80

Runs in the terminals of a local session. Replies are JSON; a refusal is JSON on stderr and
exit status 1, a wrong command line exit status 2.";

const DEFAULT_TIMEOUT_SECS: u64 = 600;
const DEFAULT_LINES: usize = 80;

/// What to do, from `treeterm agent`'s arguments and the environment.
#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    Help,
    Ask { socket: PathBuf, request: Request },
}

/// The words of a command line, with its options taken out.
struct Options {
    words: Vec<String>,
    workspace: Option<String>,
    branch: Option<String>,
    prompt: Option<String>,
    timeout_secs: Option<u64>,
    lines: Option<usize>,
    wait: bool,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Options {
            words: Vec::new(),
            workspace: None,
            branch: None,
            prompt: None,
            timeout_secs: None,
            lines: None,
            wait: false,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().cloned().ok_or_else(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--workspace" => options.workspace = Some(value()?),
                "--branch" => options.branch = Some(value()?),
                "--prompt" => options.prompt = Some(value()?),
                "--timeout" => options.timeout_secs = Some(number(arg, &value()?)?),
                "--lines" => options.lines = Some(number(arg, &value()?)?),
                "--wait" => options.wait = true,
                // What follows is words, however they begin.
                "--" => options.words.extend(args.by_ref().cloned()),
                option if option.starts_with("--") => return Err(format!("Unknown option {option}")),
                word => options.words.push(word.to_owned()),
            }
        }
        Ok(options)
    }

    fn timeout(&self) -> u64 {
        self.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS)
    }
}

fn number<T: std::str::FromStr>(option: &str, text: &str) -> Result<T, String> {
    text.parse().map_err(|_| format!("{option} needs a number, not {text}"))
}

/// `env` looks up a variable of the terminal's.
pub fn parse(args: &[String], env: impl Fn(&str) -> Option<String>) -> Result<Invocation, String> {
    let Some((command, rest)) = args.split_first() else {
        return Ok(Invocation::Help);
    };
    let options = Options::parse(rest)?;
    let request = match (command.as_str(), options.words.as_slice()) {
        ("-h" | "--help", _) => return Ok(Invocation::Help),
        ("list", []) => Request::List,
        ("fork", []) => Request::Fork {
            workspace: options
                .workspace
                .clone()
                .or_else(|| env(WORKSPACE_ENV))
                .ok_or("Not in a TreeTerm terminal: name the parent with --workspace")?,
            branch: options.branch.clone().map_or(Branch::Random, Branch::Named),
            prompt: options.prompt.clone().map_or(FirstPrompt::None, FirstPrompt::Text),
        },
        ("prompt", [workspace, text]) => Request::Prompt {
            workspace: workspace.clone(),
            text: text.clone(),
            then: if options.wait { Then::Wait { timeout_secs: options.timeout() } } else { Then::Return },
        },
        ("wait", [workspace]) => Request::Wait { workspace: workspace.clone(), timeout_secs: options.timeout() },
        ("read", [workspace]) => {
            Request::Read { workspace: workspace.clone(), lines: options.lines.unwrap_or(DEFAULT_LINES) }
        }
        _ => return Err(USAGE.to_owned()),
    };
    let socket = env(APP_SOCKET_ENV)
        .ok_or("Not in a terminal of a local TreeTerm session (TREETERM_APP_SOCKET is not set)")?;
    Ok(Invocation::Ask { socket: PathBuf::from(socket), request })
}

/// What to print of the app's reply: to stdout, or a refusal to stderr.
pub fn shown(reply: &str) -> Result<String, String> {
    let reply: Value = serde_json::from_str(reply).map_err(|error| format!("{reply} ({error})"))?;
    match (reply.get("result"), reply.get("error")) {
        (Some(result), _) => Ok(match result.get("text").and_then(Value::as_str) {
            // `read`'s screen, as it is.
            Some(text) => text.to_owned(),
            None => format!("{result:#}"),
        }),
        (None, Some(error)) => Err(format!("{error:#}")),
        (None, None) => Err(format!("Unexpected reply: {reply}")),
    }
}

/// Run `treeterm agent` to its end; the process's exit status.
pub fn run(args: &[String]) -> i32 {
    let (socket, request) = match parse(args, |key| std::env::var(key).ok()) {
        Ok(Invocation::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Ok(Invocation::Ask { socket, request }) => (socket, request),
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    let request = serde_json::to_string(&request).expect("a request serializes");
    let shown = match control_socket::call(&socket, &request) {
        Ok(reply) => shown(&reply),
        Err(error) => Err(format!("TreeTerm does not answer on {}: {error}", socket.display())),
    };
    match shown {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Invocation, String> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        parse(&args, |key| match key {
            APP_SOCKET_ENV => Some("/s".to_owned()),
            WORKSPACE_ENV => Some("here".to_owned()),
            _ => None,
        })
    }

    fn request(args: &[&str]) -> Request {
        match parsed(args) {
            Ok(Invocation::Ask { socket, request }) => {
                assert_eq!(socket, PathBuf::from("/s"));
                request
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn commands_become_requests_the_app_reads_back() {
        let (w, text) = ("w".to_owned(), "do it".to_owned());
        let cases = [
            (vec!["list"], Request::List),
            (vec!["fork"], Request::Fork { workspace: "here".into(), branch: Branch::Random, prompt: FirstPrompt::None }),
            (
                vec!["fork", "--workspace", "w", "--branch", "b", "--prompt", "do it"],
                Request::Fork { workspace: w.clone(), branch: Branch::Named("b".into()), prompt: FirstPrompt::Text(text.clone()) },
            ),
            (vec!["prompt", "w", "do it"], Request::Prompt { workspace: w.clone(), text: text.clone(), then: Then::Return }),
            (
                vec!["prompt", "--wait", "w", "--timeout", "5", "--", "--do it"],
                Request::Prompt { workspace: w.clone(), text: "--do it".into(), then: Then::Wait { timeout_secs: 5 } },
            ),
            (vec!["wait", "w"], Request::Wait { workspace: w.clone(), timeout_secs: 600 }),
            (vec!["read", "w"], Request::Read { workspace: w.clone(), lines: 80 }),
            (vec!["read", "w", "--lines", "3"], Request::Read { workspace: w, lines: 3 }),
        ];
        for (args, expected) in cases {
            let request = request(&args);
            assert_eq!(request, expected, "{args:?}");
            let line = serde_json::to_string(&request).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), request, "{line}");
        }
    }

    #[test]
    fn wrong_command_lines_are_explained() {
        for args in [vec![], vec!["--help"], vec!["-h"]] {
            assert_eq!(parsed(&args), Ok(Invocation::Help), "{args:?}");
        }
        for args in [vec!["dance"], vec!["prompt", "w"], vec!["wait"], vec!["list", "x"], vec!["fork", "w"]] {
            assert_eq!(parsed(&args), Err(USAGE.to_owned()), "{args:?}");
        }
        let error = |args: &[&str]| parsed(args).unwrap_err();
        assert_eq!(error(&["wait", "w", "--timeout"]), "--timeout needs a value");
        assert_eq!(error(&["read", "w", "--lines", "many"]), "--lines needs a number, not many");
        assert_eq!(error(&["list", "--loud"]), "Unknown option --loud");
        let outside = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            parse(&args, |_| None).unwrap_err()
        };
        assert!(outside(&["list"]).contains(APP_SOCKET_ENV));
        assert!(outside(&["fork"]).contains("--workspace"));
    }

    #[test]
    fn replies_are_shown() {
        assert_eq!(shown(r#"{"result":{"text":"a\nb","agent":null}}"#), Ok("a\nb".to_owned()));
        assert_eq!(shown(r#"{"result":{"sent":true}}"#), Ok("{\n  \"sent\": true\n}".to_owned()));
        assert!(shown(r#"{"error":{"code":"timeout","message":"m"}}"#).unwrap_err().contains("\"timeout\""));
        assert!(shown("{}").unwrap_err().starts_with("Unexpected reply"));
        assert!(shown("nonsense").unwrap_err().starts_with("nonsense"));
    }
}
