---
name: treeterm
description: "Control TreeTerm's workspaces and the agents in them from one of its terminals. Use only when the user asks to fork a TreeTerm workspace, or to start, prompt, watch or read another agent in TreeTerm. Requires TREETERM_APP_SOCKET."
---

# TreeTerm

TreeTerm keeps a tree of workspaces, each a git worktree with an AI agent in a tab. From a
terminal of a local session you can work with the other agents through `treeterm agent`.

First check that you are in such a terminal, and stop if you are not:

```bash
test -n "${TREETERM_APP_SOCKET:-}" && test -n "${TREETERM_BIN:-}"
```

`"$TREETERM_BIN" agent --help` is the authority on the commands.

## See

```bash
"$TREETERM_BIN" agent list
```

Each workspace has an `id` (use it as it is; do not guess ids), its `parent`, `branch`, `path`,
and its `agent`: the `state` it is in and the `reason`. Your own is `$TREETERM_WORKSPACE_ID`.

States: `working`; `completed` and `idle` (ready for a prompt); `user_input_required`,
`permission_request`, `safe_permission_requested` and `application_error` (it waits for the
user); `error` (its state could not be told).

## Start work in a child workspace

```bash
"$TREETERM_BIN" agent fork --branch fix-login --prompt "Fix the login redirect. Commit when done."
```

This creates a worktree on a new branch from this workspace's, starts its agent, and returns
the new workspace's id once that agent works on the prompt. It starts from committed work:
commit what the child needs first. Without `--branch` the branch gets a random name.

## Prompt, wait, read

```bash
"$TREETERM_BIN" agent prompt <workspace> "Also update the tests." --wait --timeout 1800
"$TREETERM_BIN" agent wait <workspace> --timeout 1800
"$TREETERM_BIN" agent read <workspace> --lines 120
```

`--wait` returns when the agent is not working any more: look at the state it returns.

## Rules

- An agent that waits for the user is refused (`agent_blocked`). Tell the user; do not look
  for another way to answer it.
- `agent_not_ready`: the screen is not one that takes a prompt. Read it, then decide.
- `timeout`, `prompt_stalled`: the prompt may have been delivered. Read the screen before
  sending anything again.
- Do not prompt an agent the user did not ask you to work with.
- A refusal is JSON on stderr with exit status 1; a wrong command line is exit status 2.
