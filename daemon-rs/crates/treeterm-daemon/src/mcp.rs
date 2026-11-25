//! `treeterm-daemon mcp`: the MCP server an AI agent starts in its terminal. It answers
//! nothing itself: each request goes to the daemon on this host, and on to the app that is
//! connected to it ([`crate::calls`]), whose tools these are.
//!
//! Over stdio, one JSON-RPC message a line. Requests go on their own, each with who asks, so
//! the app keeps nothing of the conversation and may come and go during it.

use std::path::PathBuf;
use std::process::ExitCode;

use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tonic::transport::{Channel, Endpoint, Uri};
use treeterm_proto::treeterm::CallRequest;
use treeterm_proto::treeterm::tree_term_daemon_client::TreeTermDaemonClient;

use crate::{MAX_MESSAGE_SIZE, socket_path};

pub const ARG: &str = "mcp";

/// Set in every terminal, and by the app in the server's own environment: whose terminal it is.
const WORKSPACE_ENV: &str = "TREETERM_WORKSPACE_ID";
const TAB_ENV: &str = "TREETERM_TAB_ID";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const SERVER_ERROR: i64 = -32000;

type Client = TreeTermDaemonClient<Channel>;

/// Who asks.
#[derive(Clone)]
struct Caller {
    workspace_id: String,
    tab_id: String,
}

impl Caller {
    fn request(&self, body: String) -> CallRequest {
        CallRequest { workspace_id: self.workspace_id.clone(), tab_id: self.tab_id.clone(), body: body.into_bytes() }
    }
}

/// A line from the agent.
#[derive(Debug, PartialEq)]
enum Message {
    /// Wants an answer.
    Request { id: Value },
    /// Does not: a notification, or an answer (nothing was asked).
    Other,
    Invalid { code: i64, reason: String },
}

fn read(line: &str) -> Message {
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(error) => return Message::Invalid { code: PARSE_ERROR, reason: error.to_string() },
    };
    let Value::Object(message) = message else {
        return Message::Invalid { code: INVALID_REQUEST, reason: "not a JSON-RPC message".to_owned() };
    };
    match (message.get("method"), message.get("id")) {
        (Some(_), Some(id)) => Message::Request { id: id.clone() },
        (Some(_), None) | (None, _) => Message::Other,
    }
}

fn error(id: &Value, code: i64, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

/// Run until the agent closes its end.
pub fn run() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => return fail(&error),
    };
    let variable = |name| std::env::var(name).unwrap_or_default();
    let caller = Caller { workspace_id: variable(WORKSPACE_ENV), tab_id: variable(TAB_ENV) };
    let socket = socket_path::socket_path();
    let served = runtime.block_on(async {
        serve(BufReader::new(tokio::io::stdin()), tokio::io::stdout(), connect(socket), caller).await
    });
    // A request still out, or stdin's thread, does not keep the process.
    runtime.shutdown_background();
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error),
    }
}

/// On stderr: stdout is the agent's.
fn fail(error: &std::io::Error) -> ExitCode {
    eprintln!("treeterm-daemon {ARG}: {error}");
    ExitCode::FAILURE
}

/// Connects when asked something, and again after the daemon was replaced or restarted.
fn connect(socket: PathBuf) -> Client {
    let channel = Endpoint::from_static("http://treeterm-daemon").connect_with_connector_lazy(tower::service_fn(
        move |_: Uri| {
            let socket = socket.clone();
            async move {
                UnixStream::connect(&socket).await.map(TokioIo::new).map_err(|error| {
                    let reason = format!("TreeTerm's daemon does not answer on {}: {error}", socket.display());
                    std::io::Error::new(error.kind(), reason)
                })
            }
        },
    ));
    TreeTermDaemonClient::new(channel)
        .max_decoding_message_size(MAX_MESSAGE_SIZE)
        .max_encoding_message_size(MAX_MESSAGE_SIZE)
}

/// Requests are answered as their answers come, until `input` ends.
async fn serve(
    input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    client: Client,
    caller: Caller,
) -> std::io::Result<()> {
    let mut lines = input.lines();
    let (answers, mut answered) = mpsc::channel::<String>(16);
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                if line.trim().is_empty() {
                    continue;
                }
                match read(&line) {
                    Message::Request { id } => {
                        let (client, request, answers) = (client.clone(), caller.request(line), answers.clone());
                        tokio::spawn(async move {
                            answers.send(ask(client, request, &id).await).await.ok(); // the agent may be gone
                        });
                    }
                    Message::Other => {}
                    Message::Invalid { code, reason } => {
                        write_line(&mut output, &error(&Value::Null, code, &reason)).await?;
                    }
                }
            }
            Some(answer) = answered.recv() => write_line(&mut output, &answer).await?,
        }
    }
}

async fn ask(mut client: Client, request: CallRequest, id: &Value) -> String {
    let refused = |reason: &str| error(id, SERVER_ERROR, reason);
    match client.call_app(request).await {
        Ok(reply) => match String::from_utf8(reply.into_inner().body) {
            // A line of its own.
            Ok(answer) => answer.replace('\n', " "),
            Err(error) => refused(&error.to_string()),
        },
        Err(status) => refused(status.message()),
    }
}

async fn write_line(output: &mut (impl AsyncWrite + Unpin), line: &str) -> std::io::Result<()> {
    output.write_all(line.as_bytes()).await?;
    output.write_all(b"\n").await?;
    output.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_agent_sends_is_told_apart() {
        let request = |id: Value| Message::Request { id };
        assert_eq!(read(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#), request(json!(3)));
        assert_eq!(read(r#"{"jsonrpc":"2.0","id":"a","method":"ping"}"#), request(json!("a")));
        for other in [r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#] {
            assert_eq!(read(other), Message::Other, "{other}");
        }
        let code = |line: &str| match read(line) {
            Message::Invalid { code, .. } => code,
            other => panic!("{other:?}"),
        };
        assert_eq!(code("{"), PARSE_ERROR);
        assert_eq!(code("[]"), INVALID_REQUEST);
    }
}
