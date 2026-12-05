---
name: desk
description: >-
  Operate the Desk CLI & TUI harness (tmux coding-agent streams): hand work off or start streams/projects,
  open a companion terminal for the user to run local sudo/interactive commands, check per-harness quota
  consumption and switch harnesses, or supervise/autopilot multiple streams at once. Use when handing work
  to another session, asking what streams are doing, needing the user to run a sudo/interactive command in a
  terminal, checking harness limits, or managing multiple Desk conversations via the harness.
---

# desk

Each Desk stream is one coding agent in its own tmux session, named `<project>/<stream>`. The user watches
and steers them in the Desk TUI (`desk`). `handoff` below is `~/.agents/skills/desk/scripts/handoff`.

Pick the branch that fits the task:

- **Need the user to run a local `sudo` or interactive command** → **Companion terminal** below.
- **Checking quota headroom or choosing/switching harnesses** → **Consumption & harnesses** below.
- **Passing work to another session, opening a stream, or registering a project** → **Handoff & new streams** below.
- **Supervising or autopiloting multiple streams, or guiding the user in the TUI** → read [`MULTI-STREAM.md`](MULTI-STREAM.md) first.

## Companion terminal (`desk shell`)

When a task requires `sudo`, an interactive login, a hardware/password prompt, or human eyes in a shell for
this stream, open the stream's `Alt+t` Companion Shell directly inside the Desk TUI instead of asking the
user to open a separate terminal:

```sh
desk shell --note "<short reason>" --cmd "<single runnable command>"
```

- **Auto-detection:** omit the stream argument when running inside a Desk stream (resolved from `$TMUX_PANE`
  or folder); pass `desk shell <project/stream> ...` when targeting another stream. Add `--cwd <dir>` to open
  in a different folder.
- **Claude Code sessions** with the `desk` MCP server may call `open_terminal(note, cmd)` equivalently.
- **Safety invariant:** pass one single-line command (join steps with `&&`). `desk shell` stages the command
  in the TUI banner and prompt **without executing it** — the user reviews it, presses Enter (or `Alt+y` /
  `[Paste]`), and enters their password.
- **Background behavior:** if the user is focused on another stream, Desk leaves their focus untouched, marks
  this stream with `⌘` in Attention (`Alt+a`), and pops the shell open the moment they switch here.
- **Done when:** `desk shell` prints `opened companion shell` or `queued companion shell`, and you tell the
  user in one line what command is staged and what to reply once it finishes.

## Consumption & harnesses (`desk usage`)

Check per-harness consumption before fanning out new streams, when an agent slows/hits a limit, or when
asked about usage:

```sh
desk usage              # clean table: Claude, Gemini (agy), Codex, OpenCode, OpenRouter, custom GPU harnesses
desk usage --json       # structured JSON (plans, windows, pace, alerts, per-harness stream counts, gpu_holder)
desk usage --refresh    # actively probe live agy/Claude/Codex quotas instead of cached local readings
```

- **Choosing a harness:** prefer a harness below 75% on active windows whose pace is `Room to spare` or
  `On pace`. For any harness configured with `"exclusive_slot": "gpu"`, check `gpu_holder` first.
- **Switching a stream mid-flight:** `desk switch <stream> --to claude|codex|agy [--note "..."] [--now]`
  writes a handoff file and carries the stream onto the new harness.
- **Done when:** you have the current window percentages/reset times from `desk usage` and pick or recommend
  a harness with headroom.

## Handoff & new streams

1. **Look.** Run `handoff list`: one line per stream and live outside tab (state, age, folder, title; `*` is
   this session). Done when you have the list; transcripts stay unread.
2. **Route.** Match on project folder first, then stream name and title. Confirm a match's current topic with
   `desk capture <target> --lines 25`:
   - live stream/tab already on this work → step 3 (directive);
   - parked or down stream on this work → `desk restore <id>`, then step 3;
   - nothing related → step 4 (new stream);
   - two plausible targets, or work spanning projects → ask the user, naming the candidates;
   - the `*` row → the work belongs in this session.
3. **Directive.** Write the brief (below) and send it:
   ```sh
   handoff send <target> <<'EOF'
   <brief>
   EOF
   ```
   Delivered at the agent's next pause when Desk server is active (or via `desk send` in standalone mode). Add
   `--now` only when requested or the agent is heading the wrong way. Done when `handoff` prints `queued` or `sent`.
4. **New project / new stream.** `desk project` lists registered projects; use the deepest folder holding the
   work. Register a new folder with `desk project <name> <folder>` (add `--mkdir` to create a missing folder;
   users can also press `Alt+N` or click `[+proj]` in the TUI). Name the stream in lowercase (`a-z`, `0-9`,
   `.`, `-`, `_`), then:
   ```sh
   desk new <project> <stream> [--worktree] [--agent claude|agy|codex|opencode] -- "$(cat <<'EOF'
   <brief>
   EOF
   )"
   ```
   Add `--worktree` (Claude-like harnesses) whenever another live stream edits the same checkout. Done when
   `desk` prints `is running`.
5. **Report** in one line: what went where and how the user reaches it (`desk` TUI / `desk attach <id>`).

## The brief

The receiver has none of this conversation, and every word enters its context:

- Open with `(From <project>/<stream or folder>.)`, then the goal and a checkable done condition.
- Carry only what it cannot discover from files: decisions made, constraints, reasons. Point to paths instead
  of pasting contents.
- Stay under 300 words; put longer detail in a file the brief names.
- When the target is busy with other work, state whether this runs before or after it.

## Gotchas

- Prefer `handoff send` over raw `desk send` so directives queue cleanly when tracked by Desk.
- For `agy` and `opencode`, `desk new` passes `--` args directly to the agent binary (`agy` needs `-- -i "<brief>"`,
  `opencode` needs `-- --prompt "<brief>"`); Claude and Codex accept a positional brief after `--`.
- Only Claude-like harnesses support `--worktree`.
