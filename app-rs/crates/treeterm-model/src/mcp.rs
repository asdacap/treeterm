//! TreeTerm's MCP server, for the AI agents in a session's terminals: what an agent sends
//! `treeterm-daemon mcp` comes here through its daemon, a request at a time, and nothing of the
//! conversation is kept. What its tools do is [`crate::control`]'s.

use std::time::Duration;

use futures::StreamExt as _;
use gpui_kit::{AsyncApp, Context, Task, WeakEntity};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use treeterm_core::calls::Call;
use treeterm_core::connection::WatchFailure;
use treeterm_core::daemon::DaemonConnection;

use crate::control::{self, Caller, Outcome, Refusal, Request, default_lines, default_timeout};
use crate::session_store::SessionStore;

/// Until calls are served again after that ended.
const RETRY: Duration = Duration::from_secs(5);

/// What is answered to a client that names no protocol version of its own.
const PROTOCOL_VERSION: &str = "2025-06-18";

const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

const STATES: &str = "States: working; completed and idle (ready for a prompt); user_input_required, \
    permission_request, safe_permission_requested and application_error (it waits for the user); error (TreeTerm could \
    not tell its state, the reason being TreeTerm's: that says nothing of the agent, so read its screen).";

/// Serve the calls made on the host of the session's daemon, for as long as the task is held.
pub fn serve(conn: DaemonConnection, cx: &mut Context<SessionStore>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            let mut calls = conn.serve_calls();
            while let Some(call) = calls.next().await {
                match call {
                    // Each on its own: a wait must not hold up the next one.
                    Ok(call) => cx
                        .spawn({
                            let this = this.clone();
                            async move |cx| answer(this, call, cx).await
                        })
                        .detach(),
                    Err(error) => match WatchFailure::from_api_error(&error) {
                        WatchFailure::OutdatedDaemon(_) => {
                            return tracing::info!(
                                "the daemon is too old for agents to ask this app"
                            );
                        }
                        WatchFailure::Other(error) => {
                            tracing::debug!(%error, "calls are not served for now")
                        }
                    },
                }
            }
            cx.background_executor().timer(RETRY).await;
        }
    })
}

async fn answer(session: WeakEntity<SessionStore>, call: Call, cx: &mut AsyncApp) {
    let caller = Caller {
        workspace: call.request.workspace_id.clone(),
        tab: call.request.tab_id.clone(),
    };
    let reply = reply(&session, &caller, &call.request.body, cx).await;
    call.answer(reply.to_string().into_bytes());
}

/// The JSON-RPC answer to the request `body`.
async fn reply(
    session: &WeakEntity<SessionStore>,
    caller: &Caller,
    body: &[u8],
    cx: &mut AsyncApp,
) -> Value {
    let rpc: Rpc = match serde_json::from_slice(body) {
        Ok(rpc) => rpc,
        Err(error) => return failure(&Value::Null, INVALID_REQUEST, &error.to_string()),
    };
    let result = match read(&rpc.method, rpc.params, caller) {
        Ok(Asked::Known(result)) => result,
        Ok(Asked::Tool(request)) => {
            tracing::info!(?caller, ?request, "an agent asks");
            tool_result(control::carry_out(session, caller, request, cx).await)
        }
        Err((code, message)) => return failure(&rpc.id, code, &message),
    };
    json!({ "jsonrpc": "2.0", "id": rpc.id, "result": result })
}

#[derive(serde::Deserialize)]
struct Rpc {
    id: Value,
    method: String,
    #[serde(default)]
    params: Map<String, Value>,
}

fn failure(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// What is asked.
enum Asked {
    /// Something whose answer is known.
    Known(Value),
    Tool(Request),
}

fn read(
    method: &str,
    mut params: Map<String, Value>,
    caller: &Caller,
) -> Result<Asked, (i64, String)> {
    match method {
        "initialize" => Ok(Asked::Known(json!({
            "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "treeterm", "version": env!("CARGO_PKG_VERSION") },
            "instructions": instructions(caller),
        }))),
        "ping" => Ok(Asked::Known(json!({}))),
        "tools/list" => Ok(Asked::Known(json!({ "tools": tools() }))),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let arguments = params.remove("arguments").unwrap_or_else(|| json!({}));
            tool(&name, arguments)
                .map(Asked::Tool)
                .map_err(|error| (INVALID_PARAMS, error))
        }
        _ => Err((METHOD_NOT_FOUND, format!("Method not found: {method}"))),
    }
}

fn tool(name: &str, arguments: Value) -> Result<Request, String> {
    fn arguments_of<T: DeserializeOwned>(arguments: Value) -> Result<T, String> {
        serde_json::from_value(arguments).map_err(|error| error.to_string())
    }
    match name {
        "list" => Ok(Request::List),
        "fork" => arguments_of(arguments).map(Request::Fork),
        "prompt" => arguments_of(arguments).map(Request::Prompt),
        "wait" => arguments_of(arguments).map(Request::Wait),
        "read" => arguments_of(arguments).map(Request::Read),
        _ => Err(format!("Unknown tool: {name}")),
    }
}

/// An agent reads a refusal, and goes on from there.
fn tool_result(outcome: Outcome) -> Value {
    let (text, is_error) = match outcome {
        Ok(result) => (
            match result.get("text").and_then(Value::as_str) {
                // `read`'s screen, as it is.
                Some(text) => text.to_owned(),
                None => format!("{result:#}"),
            },
            false,
        ),
        Err(Refusal { code, message }) => (format!("{code}: {message}"), true),
    };
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

fn instructions(caller: &Caller) -> String {
    format!(
        "TreeTerm, the terminal you run in, keeps a tree of workspaces, each a git worktree with an AI agent in a tab. \
         You are the agent of workspace {:?}. Use these tools only when the user asks you to fork a workspace, or to \
         start, prompt, watch or read another agent. They reach the workspaces of this machine's session. An agent \
         that waits for the user is not prompted (`agent_blocked`): tell the user, and do not look for another way to \
         answer it. After `timeout` or `prompt_stalled` the prompt may have been delivered: read the screen before \
         sending anything again.",
        caller.workspace
    )
}

fn tools() -> Value {
    let text = |description: &str| json!({ "type": "string", "description": description });
    let workspace = || text("The workspace's id, as `list` or `fork` gave it.");
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object", "properties": properties, "required": required, "additionalProperties": false,
            },
        })
    };
    json!([
        tool(
            "fork",
            "Fork your workspace: create a git worktree on a new branch from your workspace's current one, as a child \
             workspace in TreeTerm, and start an agent there (the one you are) that begins with the prompt. Returns the \
             child's workspace id and path once the agent is started; it then works on its own. The child starts from \
             committed work: commit what it needs first. It knows nothing of this conversation: put all it needs into \
             the prompt.",
            json!({
                "title": text("The workspace's name for the user: a few words."),
                "branch": text("The new branch's name, without slashes (it also names the worktree's directory)."),
                "prompt": text("What the agent is to do, in full. May be of several lines."),
            }),
            &["title", "branch", "prompt"],
        ),
        tool(
            "list",
            &format!(
                "The workspaces and, in each, its agent (null when none runs), the state it is in and why. {STATES}"
            ),
            json!({}),
            &[],
        ),
        tool(
            "prompt",
            "Type a prompt into another workspace's agent and press Enter. Returns once the agent is seen working on it.",
            json!({ "workspace": workspace(), "text": text("The prompt. May be of several lines.") }),
            &["workspace", "text"],
        ),
        tool(
            "wait",
            &format!(
                "Wait until another workspace's agent is not working any more; the state it is in then. {STATES}"
            ),
            json!({
                "workspace": workspace(),
                "timeout_seconds": { "type": "integer", "minimum": 0, "default": default_timeout() },
            }),
            &["workspace"],
        ),
        tool(
            "read",
            "The last lines of another workspace's agent's terminal (blank ones that follow one another are one).",
            json!({
                "workspace": workspace(),
                "lines": { "type": "integer", "minimum": 1, "default": default_lines() },
            }),
            &["workspace"],
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{Fork, Prompt, Read, Wait};

    fn caller() -> Caller {
        Caller {
            workspace: "ws-1".into(),
            tab: "tab-1".into(),
        }
    }

    fn known(method: &str, params: Value) -> Value {
        let Value::Object(params) = params else {
            panic!()
        };
        match read(method, params, &caller()) {
            Ok(Asked::Known(result)) => result,
            Ok(Asked::Tool(request)) => panic!("{request:?}"),
            Err(error) => panic!("{error:?}"),
        }
    }

    #[test]
    fn an_agent_is_introduced() {
        let hello = known("initialize", json!({ "protocolVersion": "2025-11-25" }));
        assert_eq!(hello["protocolVersion"], "2025-11-25");
        assert!(hello["capabilities"]["tools"].is_object());
        assert!(hello["instructions"].as_str().unwrap().contains("\"ws-1\""));
        assert_eq!(
            known("initialize", json!({}))["protocolVersion"],
            PROTOCOL_VERSION
        );
        assert_eq!(known("ping", json!({})), json!({}));
        let Err((code, _)) = read("resources/list", Map::new(), &caller()) else {
            panic!()
        };
        assert_eq!(code, METHOD_NOT_FOUND);
    }

    #[test]
    fn every_tool_listed_is_one_and_takes_what_its_schema_says() {
        let listed = known("tools/list", json!({}));
        let mut names = Vec::new();
        for listed in listed["tools"].as_array().unwrap() {
            let schema = &listed["inputSchema"];
            let required: Vec<&str> = schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            let mut arguments: Map<String, Value> = required
                .iter()
                .map(|name| ((*name).to_owned(), json!("x")))
                .collect();
            let name = listed["name"].as_str().unwrap();
            tool(name, arguments.clone().into()).unwrap_or_else(|error| panic!("{name}: {error}"));
            for (property, described) in schema["properties"].as_object().unwrap() {
                let value = if described["type"] == "integer" {
                    json!(3)
                } else {
                    json!("x")
                };
                arguments.insert(property.clone(), value);
            }
            tool(name, arguments.clone().into()).unwrap_or_else(|error| panic!("{name}: {error}"));
            if !required.is_empty() {
                assert!(tool(name, json!({})).is_err(), "{name}");
                arguments.insert("more".into(), json!(1));
                assert!(tool(name, arguments.into()).is_err(), "{name}");
            }
            names.push(name.to_owned());
        }
        assert_eq!(names, ["fork", "list", "prompt", "wait", "read"]);
        assert!(tool("dance", json!({})).is_err());
    }

    #[test]
    fn arguments_become_requests() {
        let call = |name: &str, arguments: Value| {
            let Value::Object(params) = json!({ "name": name, "arguments": arguments }) else {
                panic!()
            };
            match read("tools/call", params, &caller()) {
                Ok(Asked::Tool(request)) => request,
                Ok(Asked::Known(_)) | Err(_) => panic!("{name}"),
            }
        };
        assert_eq!(
            call(
                "fork",
                json!({ "title": "T", "branch": "b", "prompt": "p" })
            ),
            Request::Fork(Fork {
                title: "T".into(),
                branch: "b".into(),
                prompt: "p".into()
            })
        );
        assert_eq!(
            call("wait", json!({ "workspace": "w" })),
            Request::Wait(Wait {
                workspace: "w".into(),
                timeout_seconds: 600
            })
        );
        assert_eq!(
            call("read", json!({ "workspace": "w", "lines": 3 })),
            Request::Read(Read {
                workspace: "w".into(),
                lines: 3
            })
        );
        assert_eq!(
            call("prompt", json!({ "workspace": "w", "text": "t" })),
            Request::Prompt(Prompt {
                workspace: "w".into(),
                text: "t".into()
            })
        );
        let params = |value: Value| value.as_object().unwrap().clone();
        assert!(matches!(
            read("tools/call", params(json!({ "name": "list" })), &caller()),
            Ok(Asked::Tool(Request::List))
        ));
        let Err((code, _)) = read("tools/call", Map::new(), &caller()) else {
            panic!()
        };
        assert_eq!(code, INVALID_PARAMS);
    }

    #[test]
    fn results_and_refusals_are_text() {
        assert_eq!(
            tool_result(Ok(json!({ "text": "a\nb", "agent": null })))["content"][0]["text"],
            "a\nb"
        );
        let forked = tool_result(Ok(json!({ "workspace": "w" })));
        assert_eq!(
            (
                &forked["isError"],
                forked["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("\"w\"")
            ),
            (&json!(false), true)
        );
        let refused = tool_result(Err(Refusal::new("timeout", "still")));
        assert_eq!(
            (&refused["isError"], &refused["content"][0]["text"]),
            (&json!(true), &json!("timeout: still"))
        );
    }
}
