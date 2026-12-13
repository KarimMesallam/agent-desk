---
name: desk
description: >-
  Operate the Desk CLI & TUI harness (tmux coding-agent streams): stage a command in the per-stream
  companion shell (`desk shell`) whenever a task needs `sudo`, interactive auth/login/2FA, an irreversible
  push/deploy/migration for user confirmation, or an interactive TUI/REPL; hand work off or start
  streams/projects; check per-harness quota consumption and switch harnesses; or supervise multiple streams
  at once. Use whenever `$DESK_STREAM` is set and a step needs human confirmation or an interactive shell,
  or when managing Desk streams, handoffs, or harness limits.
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

Works identically across **every harness** (`claude`, `agy`, `codex`, `opencode`, and custom harnesses).
Whenever a step needs human authority or an interactive TTY — instead of asking the user to open a separate
terminal — open this stream's `Alt+t` Companion Shell directly inside the Desk TUI:

- **Privileged / `sudo` commands** (`sudo systemctl ...`, `apt`/`brew` installs, `/etc/*` edits)
- **Interactive auth, 2FA & secrets** (`gh auth login`, `aws sso login`, `docker login`, `npm login`, DB passphrases — keeps credentials out of model context)
- **Irreversible / high-blast-radius actions** (`git push`, `gh repo create --public`, production deploys, `terraform apply`, live DB migrations, release tags)
- **Interactive TUIs / REPLs** (`git rebase -i`, `git add -p`, `psql`/`mysql`)

```sh
desk shell --note "<short reason>" --cmd "<single runnable command>" [--expect "<pat1|pat2>"] [--on-done]
```

- **Two-way output wake-back (`--expect` / `--on-done`):** pass `--expect "<pattern>"` (case-insensitive `|` alternatives, `*` wildcards) to auto-deliver matching output back to this stream, and/or `--on-done` to reply with output + exit code once the command finishes.
  - **Never poll or block waiting for the user:** stage the command with `--expect` / `--on-done` and end your turn cleanly. The watcher stays armed at 0 CPU until the user runs it (seconds or hours later), ignores staged-command echo, redacts tokens, and wakes this stream automatically via `desk send`. Users can also push output manually anytime with `Alt+e` / `[Send Alt+e]`.
- **Windows UAC / `winget` / native Windows commands (WSL2):** pass `--windows` (`-W`) to open this stream's
  **`Alt+t` Companion Shell running native Windows PowerShell (`powershell.exe`)** right inside Desk (stages
  the command without executing it, and triggers Windows UAC dialogs natively when the user presses Enter):
  ```sh
  desk shell --windows --note "Install Blender via winget" --cmd "winget install -e --id BlenderFoundation.Blender" --on-done
  ```
- **Auto-detection:** omit the stream argument when running inside a Desk stream (resolved automatically from
  `$DESK_STREAM`, `$TMUX_PANE` / `#{session_group}`, or folder); pass `desk shell <project/stream> ...` to
  target another stream. Add `--cwd <dir>` to open in a different folder.
- **MCP alternative:** harnesses connected to `bin/desk-mcp` may call `open_terminal(note, cmd, expect, on_done)` equivalently.
- Pass a single-line command. The user reviews it in the banner, verifies the shell prompt is empty,
  presses `Alt+y` to paste it and presses Enter to run it. A new request waits for the prior banner
  to be dismissed.
- **Background behavior:** if the user is focused on another stream, Desk leaves their focus untouched, marks
  this stream with `⌘` in Attention (`Alt+a`), and pops the shell open the moment they switch here.
- **Done when:** `desk shell` prints `opened companion shell` or `queued companion shell`, and you tell the
  user in one line what command is staged (and if `--expect`/`--on-done` is set, that Desk will auto-resume once it runs).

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
3. **Directive & peer reply.** Write the brief (below) and send it:
   ```sh
   handoff send <target> [--reply | --ask] <<'EOF'
   <brief>
   EOF
   ```
   - `--reply` stamps `hop 1/2` so the target can send back a concise result via `desk reply "<summary>"` (or `handoff reply`).
   - `--ask` implies `--reply` and marks a **read-only question** (do not edit files; answer via `desk reply`).
   - **Max hop = 2:** a `hop 2/2` reply cannot auto-reply or chain another peer send — report to the user instead.
   - Reply with `desk reply --request ID "answer"` using the ID in the message. An ask relies on the agent honoring the no-edit instruction.
   - Connected sends may be delivered immediately to an idle agent. Only pending requests can be cancelled. Standalone sends go directly to the terminal.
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

- State the goal and a checkable done condition (`handoff send` stamps `From` automatically).
- Carry only what it cannot discover from files: decisions made, constraints, reasons. Point to paths instead
  of pasting contents.
- Stay under 300 words; put longer detail in a file the brief names.
- When the target is busy with other work, state whether this runs before or after it.

## Gotchas

- Prefer `handoff send` over raw `desk send` so directives queue cleanly when tracked by Desk.
- For `agy` and `opencode`, `desk new` passes `--` args directly to the agent binary (`agy` needs `-- -i "<brief>"`,
  `opencode` needs `-- --prompt "<brief>"`); Claude and Codex accept a positional brief after `--`.
- Only Claude-like harnesses support `--worktree`.
