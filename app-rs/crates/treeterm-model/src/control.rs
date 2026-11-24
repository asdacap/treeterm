//! What the `treeterm agent` command asks of the running app: see the workspaces and their
//! agents, fork one, prompt its agent, wait for it and read its screen.
//!
//! A workspace's agent is its running AI-harness tab. Nothing here moves the user: no
//! workspace is shown, no focus taken. An agent waiting for an answer or an approval is never
//! written to, so one agent cannot approve what another asks of the user. Nor is one whose
//! screen its rules ([`treeterm_core::screen_rules`]) do not know: it may be the shell, which
//! would run the prompt.

use std::time::{Duration, SystemTime};

use gpui_kit::{App, AsyncApp, Entity, Task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use treeterm_core::activity::{ActivityState, Transition};
use treeterm_core::screen_rules::Verdict;

use crate::app_store::{AppStore, ConnState};
use crate::session_store::{ChildOptions, ChildSource, SessionStore, ShowChild, WorkspaceEntry};
use crate::workspace_store::{TabContent, WorkspaceStore};

/// How often a wait looks again.
const POLL: Duration = Duration::from_millis(200);
/// How long a forked workspace and its agent have to come up.
pub const START_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a prompted agent has to be seen working.
pub const PROMPT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "camelCase", deny_unknown_fields)]
pub enum Request {
    /// Every workspace of every connected session.
    List,
    /// A child workspace; its branch gets a random name when none is given.
    Fork { workspace: String, branch: Branch, prompt: FirstPrompt },
    /// Type a prompt into the workspace's agent.
    Prompt { workspace: String, text: String, then: Then },
    /// Wait until the workspace's agent is not working.
    Wait { workspace: String, timeout_secs: u64 },
    /// The last lines of the agent's screen.
    Read { workspace: String, lines: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Branch {
    Random,
    Named(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FirstPrompt {
    None,
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Then {
    Return,
    /// Until the agent is done with it.
    Wait { timeout_secs: u64 },
}

/// Why a request was not carried out. The code is for programs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

type Outcome = Result<Value, Refusal>;

/// Answer one request line.
pub fn answer(store: &Entity<AppStore>, line: &str, cx: &mut App) -> Task<Value> {
    let request: Request = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(error) => return Task::ready(reply(Err(Refusal::new("invalid_request", error.to_string())))),
    };
    let store = store.clone();
    cx.spawn(async move |cx| reply(handle(&store, request, cx).await))
}

fn reply(outcome: Outcome) -> Value {
    match outcome {
        Ok(result) => json!({ "result": result }),
        Err(Refusal { code, message }) => json!({ "error": { "code": code, "message": message } }),
    }
}

async fn handle(store: &Entity<AppStore>, request: Request, cx: &mut AsyncApp) -> Outcome {
    match request {
        Request::List => Ok(store.read_with(cx, list)),
        Request::Fork { workspace, branch, prompt } => fork(store, &workspace, branch, prompt, cx).await,
        Request::Prompt { workspace, text, then } => {
            let agent = find(store, &workspace, cx)?.1;
            prompt(&agent, &text, then, cx).await
        }
        Request::Wait { workspace, timeout_secs } => {
            let workspace = find(store, &workspace, cx)?.1;
            wait(&workspace, Duration::from_secs(timeout_secs), cx).await
        }
        Request::Read { workspace, lines } => {
            let workspace = find(store, &workspace, cx)?.1;
            workspace.read_with(cx, |w, cx| read(w, lines, cx))
        }
    }
}

// --- looking ------------------------------------------------------------------------------------

fn sessions(store: &AppStore) -> impl Iterator<Item = (&str, &Entity<SessionStore>)> {
    store.sessions().filter_map(|slot| match &slot.state {
        ConnState::Connected(session) => Some((slot.id.as_str(), session)),
        ConnState::Connecting(_) | ConnState::Reconnecting { .. } | ConnState::Failed { .. } => None,
    })
}

fn list(store: &AppStore, cx: &App) -> Value {
    let workspaces: Vec<Value> = sessions(store)
        .flat_map(|(id, session)| {
            let session = session.read(cx);
            let rows = session.tree_rows(&Default::default(), cx);
            rows.into_iter().filter_map(move |row| {
                let workspace = session.workspace_store(&row.id)?.read(cx);
                let file = workspace.file();
                Some(json!({
                    "id": row.id,
                    "session": id,
                    "name": file.display_name(),
                    "description": file.metadata.get("description"),
                    "parent": file.parent_id,
                    "path": workspace.workspace().path,
                    "branch": file.git_branch,
                    "agent": agent(workspace, cx),
                }))
            })
        })
        .collect();
    json!({ "workspaces": workspaces })
}

/// The workspace's agent: `null` when none runs.
fn agent(workspace: &WorkspaceStore, cx: &App) -> Value {
    let Some((tab, _)) = workspace.running_harness() else {
        return Value::Null;
    };
    let reason = workspace.analyzer(&tab).map(|analyzer| analyzer.read(cx).analyzer().reason().to_owned());
    json!({
        "tab": tab,
        "state": workspace.activity_states().get(&tab).map(ActivityState::as_str),
        "reason": reason,
    })
}

fn find(
    store: &Entity<AppStore>,
    workspace: &str,
    cx: &mut AsyncApp,
) -> Result<(Entity<SessionStore>, Entity<WorkspaceStore>), Refusal> {
    store
        .read_with(cx, |store, cx| {
            sessions(store).find_map(|(_, session)| {
                let found = session.read(cx).workspace_store(workspace)?;
                Some((session.clone(), found.clone()))
            })
        })
        .ok_or_else(|| Refusal::new("workspace_not_found", format!("No workspace {workspace} in a connected session")))
}

fn harness(workspace: &WorkspaceStore) -> Result<String, Refusal> {
    match workspace.running_harness() {
        Some((tab, _)) => Ok(tab),
        None => Err(Refusal::new("no_agent", "No AI harness is running in this workspace")),
    }
}

/// `None`: not told yet.
fn state_of(workspace: &WorkspaceStore) -> Result<Option<ActivityState>, Refusal> {
    let tab = harness(workspace)?;
    Ok(workspace.activity_states().get(&tab))
}

fn verdict(workspace: &WorkspaceStore, cx: &App) -> Option<Verdict> {
    let (tab, _) = workspace.running_harness()?;
    workspace.analyzer(&tab)?.read(cx).screen_verdict(cx)
}

/// Whether the agent may be written to now.
fn takes_prompts(workspace: &WorkspaceStore, cx: &App) -> Result<(), Refusal> {
    let state = state_of(workspace)?;
    let blocked = |why: &str| Refusal::new("agent_blocked", format!("The agent waits for the user ({why}): nothing was sent"));
    if let Some(state) = state.filter(|state| state.waits_for_user()) {
        return Err(blocked(state.title()));
    }
    match verdict(workspace, cx) {
        // The agent has no rules: its state is all there is to go by.
        None | Some(Verdict::Idle { .. } | Verdict::Working { .. }) => Ok(()),
        Some(Verdict::Blocked { rule }) => Err(blocked(&rule)),
        Some(Verdict::Covered { .. } | Verdict::NoMatch) => Err(Refusal::new(
            "agent_not_ready",
            "The agent's screen is not one that takes a prompt: nothing was sent",
        )),
    }
}

fn read(workspace: &WorkspaceStore, lines: usize, cx: &App) -> Outcome {
    let tab = harness(workspace)?;
    let Some(TabContent::Terminal(terminal)) = workspace.tab_content(&tab) else {
        return Err(Refusal::new("no_agent", "The AI harness has no terminal yet"));
    };
    let screen = terminal.read(cx).buffer_lines();
    let end = screen.iter().rposition(|line| !line.trim().is_empty()).map_or(0, |last| last + 1);
    let text = screen[end.saturating_sub(lines)..end].join("\n");
    Ok(json!({ "text": text, "agent": agent(workspace, cx) }))
}

// --- acting -------------------------------------------------------------------------------------

/// Look every [`POLL`] until `done`, or refuse with `timed_out` after `timeout`.
async fn poll<T>(
    timeout: Duration,
    timed_out: Refusal,
    cx: &mut AsyncApp,
    mut done: impl FnMut(&mut AsyncApp) -> Result<Option<T>, Refusal>,
) -> Result<T, Refusal> {
    let executor = cx.background_executor().clone();
    let deadline = executor.now() + timeout;
    loop {
        if let Some(result) = done(cx)? {
            return Ok(result);
        }
        if executor.now() >= deadline {
            return Err(timed_out);
        }
        executor.timer(POLL).await;
    }
}

async fn wait(workspace: &Entity<WorkspaceStore>, timeout: Duration, cx: &mut AsyncApp) -> Outcome {
    let timed_out = Refusal::new("timeout", "The agent is still working");
    poll(timeout, timed_out, cx, |cx| {
        workspace.read_with(cx, |w, cx| {
            if w.running_harness().is_none() && w.has_harness_tab() {
                return Ok(None); // starting
            }
            Ok(match state_of(w)? {
                Some(ActivityState::Working) | None => None,
                Some(_) => Some(json!({ "agent": agent(w, cx) })),
            })
        })
    })
    .await
}

async fn prompt(workspace: &Entity<WorkspaceStore>, text: &str, then: Then, cx: &mut AsyncApp) -> Outcome {
    let before = send(workspace, text, cx).await?;
    match then {
        Then::Return => Ok(json!({ "sent": true })),
        Then::Wait { timeout_secs } => {
            taken_up(workspace, before, cx).await?;
            wait(workspace, Duration::from_secs(timeout_secs), cx).await
        }
    }
}

/// Type a prompt into the agent; when its state last changed before that.
async fn send(
    workspace: &Entity<WorkspaceStore>,
    text: &str,
    cx: &mut AsyncApp,
) -> Result<Option<SystemTime>, Refusal> {
    let (before, write) = workspace.update(cx, |w, cx| {
        takes_prompts(w, cx)?;
        let tab = harness(w)?;
        let before = w.activity_states().transitions(&tab).last().map(|last| last.timestamp);
        Ok((before, w.send_to_harness(text, cx)))
    })?;
    write.await.map_err(|error| Refusal::new("write_failed", error))?;
    Ok(before)
}

/// The agent was seen working since `before`: a state from before the prompt is not its answer.
async fn taken_up(
    workspace: &Entity<WorkspaceStore>,
    before: Option<SystemTime>,
    cx: &mut AsyncApp,
) -> Result<(), Refusal> {
    let stalled = Refusal::new(
        "prompt_stalled",
        "The prompt was sent, but the agent was not seen working on it: read its screen before sending it again",
    );
    let worked = |t: &&Transition| before.is_none_or(|before| t.timestamp > before) && t.to == ActivityState::Working;
    poll(PROMPT_TIMEOUT, stalled, cx, |cx| {
        workspace.read_with(cx, |w, _| {
            let tab = harness(w)?;
            Ok(w.activity_states().transitions(&tab).iter().rev().find(worked).map(|_| ()))
        })
    })
    .await
}

async fn fork(
    store: &Entity<AppStore>,
    parent: &str,
    branch: Branch,
    prompt_text: FirstPrompt,
    cx: &mut AsyncApp,
) -> Outcome {
    let (session, parent_store) = find(store, parent, cx)?;
    let failed = |error: String| Refusal::new("fork_failed", error);
    let child = match branch {
        Branch::Random => session
            .update(cx, |s, cx| s.quick_fork_shown(parent, ShowChild::No, cx))
            .await
            .unwrap_or_else(|_| Err("session store dropped".to_owned()))
            .map_err(failed)?,
        Branch::Named(name) => {
            let options = ChildOptions { show: ShowChild::No, ..ChildOptions::default() };
            let source = ChildSource::NewBranch { name };
            session.update(cx, |s, cx| s.create_child(parent, source, options, cx)).map_err(failed)?
        }
    };
    let timed_out = Refusal::new("timeout", format!("Workspace {child} is still being created"));
    let workspace = poll(START_TIMEOUT, timed_out, cx, |cx| {
        session.read_with(cx, |s, _| match s.entry(&child) {
            Some(WorkspaceEntry::Loaded(store)) => Ok(Some(store.clone())),
            Some(WorkspaceEntry::Loading { .. }) => Ok(None),
            Some(WorkspaceEntry::Error { error, .. }) => Err(failed(error.clone())),
            Some(WorkspaceEntry::OperationError { error, .. }) => Err(failed(error.clone())),
            None => Err(failed("The workspace was dismissed".to_owned())),
        })
    })
    .await?;
    let FirstPrompt::Text(text) = prompt_text else {
        return Ok(json!({ "workspace": child }));
    };
    // From here on the workspace is there: say so with whatever goes wrong.
    match first_prompt(&parent_store, &workspace, &text, cx).await {
        Ok(()) => Ok(json!({ "workspace": child })),
        Err(Refusal { code, message }) => {
            Err(Refusal::new(code, format!("Workspace {child} was created. {message}")))
        }
    }
}

/// Start the agent of a new workspace and prompt it, until it works on that.
async fn first_prompt(
    parent: &Entity<WorkspaceStore>,
    workspace: &Entity<WorkspaceStore>,
    text: &str,
    cx: &mut AsyncApp,
) -> Result<(), Refusal> {
    start_agent(parent, workspace, cx).await?;
    let before = send(workspace, text, cx).await?;
    taken_up(workspace, before, cx).await
}

/// An agent running in `workspace` (the parent's, when its first tab is none), past its
/// start-up.
async fn start_agent(
    parent: &Entity<WorkspaceStore>,
    workspace: &Entity<WorkspaceStore>,
    cx: &mut AsyncApp,
) -> Result<(), Refusal> {
    let app = parent.read_with(cx, |w, _| {
        let (tab, _) = w.running_harness()?;
        Some(w.file().app_states[&tab].application_id.clone())
    });
    workspace.update(cx, |w, cx| {
        if w.has_harness_tab() {
            return Ok(());
        }
        let app = app.ok_or_else(|| Refusal::new("no_agent", "Neither workspace has an AI harness"))?;
        match w.add_tab(&app, cx) {
            Some(_) => Ok(()),
            None => Err(Refusal::new("no_agent", format!("There is no application {app}"))),
        }
    })?;
    let timed_out = Refusal::new("timeout", "The agent did not get ready");
    poll(START_TIMEOUT, timed_out, cx, |cx| {
        workspace.read_with(cx, |w, cx| {
            let Some((tab, _)) = w.running_harness() else {
                return Ok(None); // its PTY is being created
            };
            if w.analyzer(&tab).is_none() {
                return Ok(None); // its terminal is attaching
            }
            match verdict(w, cx) {
                Some(Verdict::Idle { .. }) => Ok(Some(())),
                Some(Verdict::Blocked { rule }) => {
                    Err(Refusal::new("agent_blocked", format!("The agent waits for the user ({rule})")))
                }
                Some(Verdict::Working { .. } | Verdict::Covered { .. } | Verdict::NoMatch) => Ok(None),
                None => Err(Refusal::new("agent_unknown", "Nothing tells when this agent is ready: it has no screen rules")),
            }
        })
    })
    .await
}
