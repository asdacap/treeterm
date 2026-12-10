//! What an AI agent in one of a session's terminals can have this app do (its tools, see
//! [`crate::mcp`]): see the workspaces and their agents, fork a workspace with a prompt, prompt
//! its agent, wait for it and read its screen.
//!
//! Only within the session whose daemon the agent runs on: what runs on an ssh host has no say
//! over this machine or another host.
//!
//! A workspace's agent is its running AI-harness tab. Nothing here moves the user: no
//! workspace is shown, no focus taken. An agent waiting for an answer or an approval is never
//! written to, so one agent cannot approve what another asks of the user. Nor is one whose
//! screen its rules ([`treeterm_core::screen_rules`]) do not know: it may be the shell, which
//! would run the prompt.

use std::time::{Duration, SystemTime};

use gpui_kit::{App, AsyncApp, Context, Entity, WeakEntity};
use serde::Deserialize;
use serde_json::{Value, json};
use treeterm_core::activity::{ActivityState, Transition};
use treeterm_core::agent_launch::{FirstPrompt, MAX_PROMPT_BYTES};
use treeterm_core::screen_rules::Verdict;

use crate::apps::{AI_HARNESS_PREFIX, AppKind};
use crate::child_dialog::name_problem;
use crate::session_store::{
    BranchName, ChildOptions, ChildSource, FirstTab, SessionStore, ShowChild, WorkspaceEntry,
};
use crate::workspace_store::{TabContent, WorkspaceStore};

/// How often a wait looks again.
const POLL: Duration = Duration::from_millis(200);
/// How long a forked workspace and its agent have to come up.
pub const START_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a prompted agent has to be seen working.
pub const PROMPT_TIMEOUT: Duration = Duration::from_secs(30);

/// Who asks: whose terminal it is asked from, in the caller's words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub workspace: String,
    pub tab: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Every workspace of the session.
    List,
    Fork(Fork),
    Prompt(Prompt),
    Wait(Wait),
    Read(Read),
}

/// A child of the caller's workspace, whose agent begins with a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fork {
    pub title: String,
    pub branch: String,
    pub prompt: String,
}

/// Type a prompt into the workspace's agent.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prompt {
    pub workspace: String,
    pub text: String,
}

/// Wait until the workspace's agent is not working.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    pub workspace: String,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

/// The last lines of the agent's screen.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
    pub workspace: String,
    #[serde(default = "default_lines")]
    pub lines: usize,
}

pub fn default_timeout() -> u64 {
    600
}

pub fn default_lines() -> usize {
    80
}

/// Why a request was not carried out. The code is for programs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub type Outcome = Result<Value, Refusal>;

/// Carry out what `caller` asks of its session. Held weakly, as everything here is: what waits
/// does not keep a session that is gone.
pub async fn carry_out(
    session: &WeakEntity<SessionStore>,
    caller: &Caller,
    request: Request,
    cx: &mut AsyncApp,
) -> Outcome {
    match request {
        Request::List => look(session, cx, list),
        Request::Fork(asked) => fork(session, caller, asked, cx).await,
        Request::Prompt(Prompt { workspace, text }) => {
            let workspace = find(session, &workspace, cx)?;
            checked_text(&text)?;
            let before = send(&workspace, &text, cx).await?;
            taken_up(&workspace, before, cx).await?;
            look(
                &workspace,
                cx,
                |w, cx| json!({ "sent": true, "agent": agent(w, cx) }),
            )
        }
        Request::Wait(Wait {
            workspace,
            timeout_seconds,
        }) => {
            let workspace = find(session, &workspace, cx)?;
            wait(&workspace, Duration::from_secs(timeout_seconds), cx).await
        }
        Request::Read(Read { workspace, lines }) => {
            let workspace = find(session, &workspace, cx)?;
            look(&workspace, cx, |w, cx| read(w, lines, cx))?
        }
    }
}

fn gone() -> Refusal {
    Refusal::new(
        "disconnected",
        "TreeTerm closed this session, or the workspace",
    )
}

fn look<S: 'static, T>(
    store: &WeakEntity<S>,
    cx: &mut AsyncApp,
    read: impl FnOnce(&S, &App) -> T,
) -> Result<T, Refusal> {
    store.read_with(cx, read).map_err(|_| gone())
}

fn change<S: 'static, T>(
    store: &WeakEntity<S>,
    cx: &mut AsyncApp,
    update: impl FnOnce(&mut S, &mut Context<S>) -> T,
) -> Result<T, Refusal> {
    store.update(cx, update).map_err(|_| gone())
}

// --- looking ------------------------------------------------------------------------------------

fn list(session: &SessionStore, cx: &App) -> Value {
    let rows = session.tree_rows(&Default::default(), cx);
    let workspaces: Vec<Value> = rows
        .into_iter()
        .filter_map(|row| {
            let workspace = session.workspace_store(&row.id)?.read(cx);
            let file = workspace.file();
            Some(json!({
                "id": row.id,
                "name": file.display_name(),
                "description": file.metadata.get("description"),
                "parent": file.parent_id,
                "path": workspace.workspace().path,
                "branch": file.git_branch,
                "agent": agent(workspace, cx),
            }))
        })
        .collect();
    json!({ "workspaces": workspaces })
}

/// The workspace's agent: `null` when none runs.
fn agent(workspace: &WorkspaceStore, cx: &App) -> Value {
    let Some((tab, _)) = workspace.running_harness() else {
        return Value::Null;
    };
    let reason = workspace
        .analyzer(&tab)
        .map(|analyzer| analyzer.read(cx).analyzer().reason().to_owned());
    json!({
        "tab": tab,
        "state": workspace.activity_states().get(&tab).map(ActivityState::as_str),
        "reason": reason,
    })
}

fn find(
    session: &WeakEntity<SessionStore>,
    workspace: &str,
    cx: &mut AsyncApp,
) -> Result<WeakEntity<WorkspaceStore>, Refusal> {
    look(session, cx, |session, _| {
        session.workspace_store(workspace).map(Entity::downgrade)
    })?
    .ok_or_else(|| {
        Refusal::new(
            "workspace_not_found",
            format!("No workspace {workspace:?} in this session"),
        )
    })
}

fn harness(workspace: &WorkspaceStore) -> Result<String, Refusal> {
    match workspace.running_harness() {
        Some((tab, _)) => Ok(tab),
        None => Err(Refusal::new(
            "no_agent",
            "No AI harness is running in this workspace",
        )),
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
    let blocked = |why: &str| {
        Refusal::new(
            "agent_blocked",
            format!("The agent waits for the user ({why}): nothing was sent"),
        )
    };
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
        return Err(Refusal::new(
            "no_agent",
            "The AI harness has no terminal yet",
        ));
    };
    let text = last_lines(&terminal.read(cx).buffer_lines(), lines);
    Ok(json!({ "text": text, "agent": agent(workspace, cx) }))
}

/// The last `count` lines of a terminal. A run of blank ones is one: a full-screen agent's are
/// most of its screen.
fn last_lines(terminal: &[String], count: usize) -> String {
    let blank = |line: &str| line.trim().is_empty();
    let mut lines: Vec<&str> = Vec::new();
    for line in terminal.iter().rev().map(String::as_str) {
        if lines.len() == count {
            break;
        }
        if blank(line) && lines.last().is_none_or(|below| blank(below)) {
            continue;
        }
        lines.push(line);
    }
    lines.reverse();
    lines.join("\n")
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

async fn wait(
    workspace: &WeakEntity<WorkspaceStore>,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> Outcome {
    let timed_out = Refusal::new("timeout", "The agent is still working");
    poll(timeout, timed_out, cx, |cx| {
        look(workspace, cx, |w, cx| {
            if w.running_harness().is_none() && w.has_harness_tab() {
                return Ok(None); // starting
            }
            Ok(match state_of(w)? {
                Some(ActivityState::Working) | None => None,
                Some(_) => Some(json!({ "agent": agent(w, cx) })),
            })
        })?
    })
    .await
}

/// Type a prompt into the agent; when its state last changed before that.
async fn send(
    workspace: &WeakEntity<WorkspaceStore>,
    text: &str,
    cx: &mut AsyncApp,
) -> Result<Option<SystemTime>, Refusal> {
    let (before, write) = change(workspace, cx, |w, cx| {
        takes_prompts(w, cx)?;
        let tab = harness(w)?;
        let before = w
            .activity_states()
            .transitions(&tab)
            .last()
            .map(|last| last.timestamp);
        Ok((before, w.send_to_harness(text, cx)))
    })??;
    write
        .await
        .map_err(|error| Refusal::new("write_failed", error))?;
    Ok(before)
}

/// The agent was seen working since `before`: a state from before the prompt is not its answer.
async fn taken_up(
    workspace: &WeakEntity<WorkspaceStore>,
    before: Option<SystemTime>,
    cx: &mut AsyncApp,
) -> Result<(), Refusal> {
    let stalled = Refusal::new(
        "prompt_stalled",
        "The prompt was sent, but the agent was not seen working on it: read its screen before sending it again",
    );
    let worked = |t: &&Transition| {
        before.is_none_or(|before| t.timestamp > before) && t.to == ActivityState::Working
    };
    poll(PROMPT_TIMEOUT, stalled, cx, |cx| {
        look(workspace, cx, |w, _| {
            let tab = harness(w)?;
            Ok(w.activity_states()
                .transitions(&tab)
                .iter()
                .rev()
                .find(worked)
                .map(|_| ()))
        })?
    })
    .await
}

fn checked_text(text: &str) -> Result<(), Refusal> {
    let invalid = |why: String| Err(Refusal::new("invalid_prompt", why));
    if text.trim().is_empty() {
        return invalid("The prompt is empty".to_owned());
    }
    if text.len() > MAX_PROMPT_BYTES {
        return invalid(format!(
            "The prompt is {} bytes, of at most {MAX_PROMPT_BYTES}: write the rest to a file and name it",
            text.len()
        ));
    }
    // No terminal input, and no argument, holds one.
    if text.contains('\0') {
        return invalid("The prompt has a NUL character".to_owned());
    }
    Ok(())
}

/// How a forked workspace's agent gets its prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delivery {
    /// On its command line.
    Argument,
    /// Typed, once its screen's rules know that it takes one.
    Typed,
}

/// The AI harness that a fork asked for from `tab` runs: that tab's, or its workspace's.
fn callers_harness(workspace: &WorkspaceStore, tab: &str) -> Result<String, Refusal> {
    let tabs = &workspace.file().app_states;
    let its_own = tabs
        .get(tab)
        .filter(|tab| tab.application_id.starts_with(AI_HARNESS_PREFIX));
    match its_own {
        Some(tab) => Ok(tab.application_id.clone()),
        None => Ok(tabs[&harness(workspace)?].application_id.clone()),
    }
}

fn delivery(session: &SessionStore, application_id: &str) -> Result<Delivery, Refusal> {
    let app = session.registry().get(application_id);
    let Some(AppKind::AiHarness { command, agent, .. }) = app.map(|app| &app.kind) else {
        return Err(Refusal::new(
            "no_agent",
            format!("The AI harness {application_id} is not in TreeTerm's settings"),
        ));
    };
    if agent.begins_with_prompt(command) {
        return Ok(Delivery::Argument);
    }
    if session.knows_screen_of(command) {
        return Ok(Delivery::Typed);
    }
    Err(Refusal::new(
        "agent_unknown",
        format!(
            "Nothing tells when the agent that {command:?} starts takes a prompt: in TreeTerm's settings, choose which \
             agent it is, or put \"$TREETERM_PROMPT\" into its command. Nothing was created"
        ),
    ))
}

async fn fork(
    session: &WeakEntity<SessionStore>,
    caller: &Caller,
    asked: Fork,
    cx: &mut AsyncApp,
) -> Outcome {
    let parent = find(session, &caller.workspace, cx)?;
    let (title, branch) = (
        asked.title.trim().to_owned(),
        asked.branch.trim().to_owned(),
    );
    if title.is_empty() || branch.is_empty() {
        return Err(Refusal::new(
            "invalid_name",
            "The title or the branch is empty",
        ));
    }
    if let Some(problem) = name_problem(&branch) {
        return Err(Refusal::new("invalid_name", problem));
    }
    checked_text(&asked.prompt)?;
    let harness = look(&parent, cx, |w, _| callers_harness(w, &caller.tab))??;
    let delivery = look(session, cx, |s, _| delivery(s, &harness))??;

    let failed = |error: String| Refusal::new("fork_failed", error);
    let options = ChildOptions {
        display_name: Some(title),
        branch_name: BranchName::Chosen,
        first_tab: FirstTab::Harness {
            application_id: harness,
            prompt: FirstPrompt::Text(asked.prompt.clone()),
        },
        show: ShowChild::No,
        ..ChildOptions::default()
    };
    let source = ChildSource::NewBranch { name: branch };
    let child = change(session, cx, |s, cx| {
        s.create_child(&caller.workspace, source, options, cx)
    })?
    .map_err(failed)?;
    let timed_out = Refusal::new(
        "timeout",
        format!("Workspace {child} is still being created"),
    );
    let workspace = poll(START_TIMEOUT, timed_out, cx, |cx| {
        look(session, cx, |s, _| match s.entry(&child) {
            Some(WorkspaceEntry::Loaded(store)) => Ok(Some(store.downgrade())),
            Some(WorkspaceEntry::Loading { .. }) => Ok(None),
            Some(WorkspaceEntry::Error { error, .. }) => Err(failed(error.clone())),
            Some(WorkspaceEntry::OperationError { error, .. }) => Err(failed(error.clone())),
            None => Err(failed("The workspace was dismissed".to_owned())),
        })?
    })
    .await?;
    // From here on the workspace is there: say so with whatever goes wrong.
    match begin(&workspace, delivery, &asked.prompt, cx).await {
        Ok(()) => look(
            &workspace,
            cx,
            |w, _| json!({ "workspace": child, "path": w.workspace().path, "branch": w.file().git_branch }),
        ),
        Err(Refusal { code, message }) => Err(Refusal::new(
            code,
            format!("Workspace {child} was created, but: {message}"),
        )),
    }
}

/// Until a new workspace's agent has its prompt.
async fn begin(
    workspace: &WeakEntity<WorkspaceStore>,
    delivery: Delivery,
    text: &str,
    cx: &mut AsyncApp,
) -> Result<(), Refusal> {
    started(workspace, cx).await?;
    match delivery {
        Delivery::Argument => Ok(()),
        Delivery::Typed => {
            ready(workspace, cx).await?;
            let before = send(workspace, text, cx).await?;
            taken_up(workspace, before, cx).await
        }
    }
}

/// The agent's command is started.
async fn started(workspace: &WeakEntity<WorkspaceStore>, cx: &mut AsyncApp) -> Result<(), Refusal> {
    let timed_out = Refusal::new("timeout", "The agent was not started");
    poll(START_TIMEOUT, timed_out, cx, |cx| {
        look(workspace, cx, |w, _| {
            if w.running_harness().is_some() {
                return Ok(Some(()));
            }
            let failed = w
                .file()
                .app_states
                .keys()
                .find_map(|tab| match w.tab_content(tab) {
                    Some(TabContent::Failed(error)) => Some(error),
                    Some(_) | None => None,
                });
            match failed {
                Some(error) => Err(Refusal::new("no_agent", error)),
                None if w.has_harness_tab() => Ok(None),
                None => Err(Refusal::new("no_agent", "Its tab was closed")),
            }
        })?
    })
    .await
}

/// The agent is past its start-up, and takes a prompt.
async fn ready(workspace: &WeakEntity<WorkspaceStore>, cx: &mut AsyncApp) -> Result<(), Refusal> {
    let timed_out = Refusal::new(
        "timeout",
        "The agent did not get ready: it was not prompted",
    );
    poll(START_TIMEOUT, timed_out, cx, |cx| {
        look(workspace, cx, |w, cx| {
            harness(w)?;
            match verdict(w, cx) {
                Some(Verdict::Idle { .. }) => Ok(Some(())),
                Some(Verdict::Blocked { rule }) => Err(Refusal::new(
                    "agent_blocked",
                    format!("The agent waits for the user ({rule})"),
                )),
                // Its terminal may still be attaching.
                Some(Verdict::Working { .. } | Verdict::Covered { .. } | Verdict::NoMatch)
                | None => Ok(None),
            }
        })?
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_lines_do_not_push_the_text_out() {
        let terminal: Vec<String> = ["old", "", " ", "answer", "", "", "", "> ", "", ""]
            .map(str::to_owned)
            .into();
        assert_eq!(last_lines(&terminal, 80), "old\n \nanswer\n\n> ");
        assert_eq!(last_lines(&terminal, 3), "answer\n\n> ");
        assert_eq!(last_lines(&terminal, 0), "");
        assert_eq!(last_lines(&[], 3), "");
    }

    #[test]
    fn prompts_fit_an_argument_and_a_terminal() {
        let code = |text: &str| checked_text(text).map_err(|refusal| refusal.code);
        assert_eq!(code("Fix it\n\nplease"), Ok(()));
        assert_eq!(code(&"x".repeat(MAX_PROMPT_BYTES)), Ok(()));
        for text in ["", " \n", "a\0b", &"x".repeat(MAX_PROMPT_BYTES + 1)] {
            assert_eq!(code(text), Err("invalid_prompt"));
        }
    }
}
