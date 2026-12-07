# agent-desk (`desk`)

A native Rust TUI cockpit and CLI for running multiple CLI coding agents (`claude`, `codex`, `gemini`, `opencode`, `pi`, `agy` (Antigravity), or any custom CLI harness) in parallel across multiple repositories — backed by `tmux` so every agent survives terminal closes, SSH drops, and restarts.

<p align="center">
  <img src="docs/assets/demo-cockpit.gif" alt="agent-desk cockpit demo: Quiet Linear fleet rail, clickable Markdown & code links, live Git Diff, read-only frosted skim preview, side-by-side split, Mission Control Wall, per-harness consumption limits, and Resume Past Chat" width="100%" />
</p>

## Why

Running 4–10 coding agents across several repos quickly outgrows raw tmux tabs:

- You lose track of which agent is waiting on input vs still running vs finished.
- Switching terminals or rebooting loses your layout and session mapping.
- Switching an active conversation between harnesses (for example Claude -> Codex or Gemini when one hits a rate limit) means manually writing a summary and restarting.
- Agents that need a privileged or interactive command (`sudo`, `docker login`, `gh auth`) can't hand you a ready terminal in the right folder.

`agent-desk` puts a fast, keyboard-first cockpit (`desk-ui`) over standard tmux sessions without locking you in. Quit the TUI at any time (`Alt+Shift+Q`) and every agent keeps running untouched in tmux (`Alt+Enter` drops straight into raw tmux).

## Features

- **Persistent tmux-backed streams (`<project>/<stream>`)**: `desk new`, `desk ls`, `desk park` / `desk restore` (press `r` on a stopped stream or `A` to bulk-restore all unparked streams after a reboot without stealing focus), `desk reload` (`F5` / `Ctrl+Space r` to restart the active harness in place on its saved conversation after updating skills/settings), `desk rename`, and `desk send` (with `--interrupt` for urgent steering).
- **Flexible project organization**: register (`Alt+N`), reorder (`J`/`K` or `Shift+↑/↓` in Rail or Settings — `#1..#99` stream jump numbers follow your custom project order), color-code, and safely unregister projects (`x` on a project header or `desk project <name> --remove`, never deleting files on disk).
- **Quiet Linear Fleet Rail & read-only skim preview**:
  - Streams needing you (pending shell request, held question, or newly finished turn) surface cleanly at the top under `NEEDS YOU`, with a left-aligned semantic status gutter (`●` ask, `◐` working, `✓` done, `◌` parked) and a subtle built-in sonar chime (distinct tones for finished vs waiting; muteable via `Alt+p` or `config.json`).
  - Press `Alt+b` and arrow through the rail (`↑`/`↓`) to **skim** running streams live with a slate-grey preview overlay without marking unread streams as read. Press `Esc` to snap back to your active stream, or `Enter` to open. Automatically disabled on narrow viewports (<85 cols).
- **Resume past chats into Desk (`Alt+o` / `desk chats` / `desk adopt`)**:
  - Browse and filter saved conversations across **Claude Code**, **Antigravity (`agy`)**, **Codex**, **Gemini CLI**, and **Pi** by project or keyword, customize the stream name or compatible harness, and resume any past session straight into a persistent Desk stream.
- **Multi-pane cockpit**:
  - Focus mode, Side-by-side (`Alt+\`, up to 3 live PTYs), Top/Bottom split (`Alt+-`), Zen zoom (`Alt+z`), and a live multi-terminal **Mission Control Wall** (`Alt+w`).
  - Right Inspector (`Alt+i`) with live Git status, clickable `CHANGED DOCS`, unified diff, and recent commits (`Alt+d`).
  - Per-stream **Companion Shell** drawer (`Alt+t`) opening in the active stream's working directory.
- **Safe agent-triggered companion terminal (`desk shell`)**:
  - Agents can request a human-operated terminal via `desk shell --cmd "..." --note "..."` (or the `open_terminal` MCP tool).
  - Commands are **staged into your shell prompt and never auto-executed** (`\r`/`\n` rejected and stripped), so you inspect and press `Enter` yourself for `sudo` or interactive commands.
- **Cross-harness handoff (`desk switch`)**:
  - Hand a stream cleanly between `claude`, `codex`, `agy`, and custom `claude_like` harnesses with a generated handoff summary and optional note (`Alt+s`).
- **Per-harness consumption & limits (`desk usage` / `Alt+u`)**:
  - Live usage table and top-bar pills across harnesses, plus optional exclusive local-GPU slot tracking and HTTP `health_url` liveness/model probing via `config.json`.
- **Bundled agent skill (`skills/desk/`)**:
  - Teaches your coding agents how to request a companion terminal, inspect sibling streams, check usage limits, and coordinate multi-stream workflows.
- **Terminal polish & clickable files**:
  - Clickable HTTP/HTTPS URLs and existing local file paths (Markdown `.md` highlighted in mint, relative/absolute code & text files underlined, including `:line` and `#L42-L55` anchors) open cleanly in your browser — rendered as GFM Markdown or line-numbered dark HTML previews even in standalone mode.
  - Drag/double-click/triple-click logical UTF-8 copy via OSC 52 (`pbcopy` on macOS, `tmux load-buffer` when nested), and UAX #9 BiDi/RTL reordering for mixed Arabic/Hebrew + code diffs without double-reversing native-BiDi harnesses.

## Agent-Triggered Companion Shell (`desk shell`)

When an agent needs a `sudo`, login, or interactive command run in its working folder, it calls `desk shell --cmd "..." --note "..."` (or the `open_terminal` MCP tool). The per-stream Companion Shell drawer pops open with an amber request banner and **stages the command onto your prompt without pressing Enter** — keeping you in full control while hiding cleanly when you switch streams.

<p align="center">
  <img src="docs/assets/demo-shell.gif" alt="agent-desk per-stream companion shell demo: agent stages sudo command safely without auto-executing" width="100%" />
</p>

<details>
<summary>Static 3-pane cockpit screenshot (Fleet Rail + Claude Code + Live Git Diff)</summary>
<p align="center">
  <img src="docs/assets/hero.png" alt="agent-desk 3-pane cockpit with Fleet Rail, Claude Code, and Live Git Diff" width="100%" />
</p>
</details>

## Requirements

- Linux, macOS, or WSL2
- `tmux` >= 3.2
- `python3` >= 3.10
- At least one CLI coding agent on `PATH` (`claude`, `codex`, `gemini`, `opencode`, `pi`, `agy`, or any custom harness in `config.json`)
- Rust toolchain (`cargo`) only if building from source

## Install

### Prebuilt release (Linux / macOS / WSL2 — no Rust toolchain needed)

```bash
curl -fsSL https://raw.githubusercontent.com/KarimMesallam/agent-desk/main/scripts/install.sh | bash
```

Downloads the latest release tarball for your platform (`x86_64` / `arm64` on Linux and macOS) into `~/.local/share/agent-desk` and links `desk`, `desk-ui`, `desk-mcp`, `desk-stop`, `desk-ask`, and `desk-agy-hook` into `~/.local/bin`.

### From source (requires Rust `cargo`)

```bash
git clone https://github.com/KarimMesallam/agent-desk.git
cd agent-desk
./scripts/install.sh
```

Builds `bin/desk-ui` locally in release mode and links the commands into `~/.local/bin`.

### Initialize projects, `agy` hooks & optional agent skill

```bash
desk init --project myapp ~/code/myapp
```

This creates `~/.config/desk/projects.json` and `~/.config/desk/config.json` (preserving any existing files), merges an `"agent-desk"` lifecycle hook entry into `~/.gemini/config/hooks.json` when Antigravity (`agy`) is present so `ask_question` dialogs immediately surface in `ATTENTION`, and installs the bundled `desk` skill into `~/.agents/skills/desk` — symlinking it automatically for Claude (`~/.claude/skills/desk`), Antigravity (`~/.gemini/config/skills/desk`), Codex (`~/.codex/skills/desk`), and OpenCode (`~/.config/opencode/skills/desk`) when present (use `--no-agy-hooks` or `--no-skill` to skip either).

### Clean uninstall

```bash
desk uninstall --dry-run   # preview every change first
desk uninstall             # removes only hooks, skills, and symlinks Desk added
desk uninstall --purge     # also removes ~/.config/desk and ~/.local/state/desk
```

`desk uninstall` reads `~/.config/desk/install-manifest.json` and removes **only** what Desk itself added: it pops only the `"agent-desk"` key from `~/.gemini/config/hooks.json` (preserving all your other hooks and deleting the file only if empty), leaves pre-existing custom skills untouched, and never touches unrelated binaries or running tmux sessions.

### Start the cockpit

```bash
desk new myapp feat --agent claude --worktree
desk ui
```

## Keybindings (`desk-ui`)

> **macOS tip:** Enable **"Use Option as Meta / Esc+"** in your terminal emulator (Terminal.app, iTerm2, Ghostty, WezTerm, Kitty) so `Alt+` shortcuts don't insert special characters — or use the `Ctrl+Space` leader equivalents (`Ctrl+Space` followed by `s`, `w`, `a`, `t`, `o`, `u`, `,`, `1..99`).

| Shortcut | Action |
| --- | --- |
| `Alt+p` | Command Palette (fuzzy search streams & commands) |
| `Alt+b` / `Ctrl+Space s` | Focus Fleet Rail (`↑`/`↓` skim, `Enter` open, `r`/`A` restore, `J`/`K` or `Shift+↑/↓` reorder project, `P` add / `x` remove project) |
| `Alt+a` / `Ctrl+Space a` | Jump to next stream needing you (shell request -> question -> finished) |
| `Alt+j` / `Alt+k` | Next / previous stream (also `Ctrl+Space )` / `(`) |
| `Alt+1..99` / `Ctrl+Space 1..99` | Jump directly to stream `#1..#99` (hold `Alt` & tap two digits, or `Ctrl+Space` + digits) |
| `Alt+w` / `Ctrl+Space w` | Mission Control Wall (live multi-terminal grid) |
| `Alt+\` / `Alt+-` | Split 2–3 live harnesses side-by-side / top-bottom |
| `Alt+h` / `Alt+l` / `Alt+q` | Move between splits / close active split slot |
| `Alt+z` | Zen zoom active harness |
| `Alt+i` / `Alt+d` | Toggle Right Inspector / Live Git Diff |
| `Alt+t` / `Ctrl+Space t` | Toggle Companion Shell (`Alt+y` pastes staged agent command) |
| `Alt+c` / `Ctrl+Space c` | Clear current prompt safely (multiline-aware; never exits an empty agent) |
| `Alt+u` / `Ctrl+Space u` | Harness Consumption & Limits modal |
| `Alt+,` / `Ctrl+Space ,` | Settings modal (default harness, sound, BiDi, file opener, harnesses, project colors) |
| `Alt+n` / `Alt+N` | New stream modal / New project modal |
| `Alt+o` / `Ctrl+Space o` | Resume past chat (Claude, `agy`, Codex) into a Desk stream |
| `Alt+r` / `F2` | Rename current stream live (zero agent restart) |
| `Alt+s` | Switch harness (`claude` <-> `codex` <-> `agy` <-> custom `claude_like`) with handoff |
| `Alt+g` / `Ctrl+Space b` | Broadcast directive to stream, project, or all live streams |
| `Alt+x` | Close modal (Park / Remove / End / Move) |
| `Click` / `Ctrl+Click` | Open any URL, `.md` doc, or relative/absolute file path (`:line` / `#L42`) in browser |
| `Alt+Enter` | Escape hatch to raw `tmux attach` |
| `Alt+Shift+Q` | Quit cockpit (all tmux streams stay alive) |
| `Alt+?` | Full shortcut help |

Keys reserved for the active agent (never intercepted): `Ctrl+C`, `Ctrl+D`, `Ctrl+B`, `Ctrl+R`, `Ctrl+O`, `Alt+m`, `Shift+Enter`, `Shift+Tab`, `Esc`.

## CLI Reference

```bash
desk init [--project NAME DIR] [--no-agy-hooks] [--no-skill]  # First-time setup
desk update [--check] [--version vX.Y.Z]                      # Check for or install a newer release
desk --version                                                # Show installed agent-desk version
desk uninstall [--dry-run] [--purge] [--keep-bins]            # Surgical uninstall
desk project NAME DIR [--mkdir]                               # Register a project folder
desk project NAME --remove                                    # Unregister a project from Desk (files untouched)
desk new PROJECT STREAM [--agent claude] [--worktree] [--yolo] [-- <prompt>]
desk chats [PROJECT] [--agent claude|agy|codex] [--json]      # List saved past conversations
desk adopt ID PROJECT [STREAM] [--agent claude|agy|codex]     # Resume a past chat into Desk
desk ls [--json]                              # Fleet status & unread finished marks
desk ui                                       # Launch the Rust TUI cockpit
desk attach STREAM                            # Attach raw tmux to a stream
desk send STREAM "message" [--interrupt]      # Steer a running stream
desk shell [--cmd "..."] [--note "..."]       # Open companion shell for current stream (stages only)
desk usage [--json] [--refresh]               # Per-harness consumption & limits
desk switch STREAM --to codex [--note "..."]  # Hand off conversation between harnesses
desk park STREAM / desk restore STREAM        # Stop & resume later on saved conversation
desk rename STREAM NEW_NAME                   # Live rename without restarting the agent
desk rm STREAM [--park]                       # Forget stream (files & history stay on disk)
```

## Configuration (`~/.config/desk/config.json`)

Everything personal or environment-specific lives in `~/.config/desk/config.json` (editable directly inside `desk-ui` via **`Alt+,`**, never required; sensible defaults work out of the box):

```json
{
  "owner": "Alex",
  "default_agent": "claude",
  "default_worktree": false,
  "project_order": ["webapp", "api", "infra"],
  "project_colors": {
    "webapp": "rose",
    "api": "blue",
    "infra": "#6FD6C0"
  },
  "harnesses": {
    "claude": {
      "extra_args": []
    },
    "local-gpu": {
      "binary": "claude-local",
      "claude_like": true,
      "worktree": true,
      "native_bidi": true,
      "exclusive_slot": "gpu",
      "health_url": "http://127.0.0.1:8080/health",
      "label": "Local GPU",
      "tag": "lg"
    }
  },
  "sound": {
    "enabled": true,
    "volume": 1.0,
    "background_only": false
  }
}
```

- **`owner`**: Name used in handoff notes (defaults to `"User"`).
- **`default_agent`**: Default harness selected in `Alt+n` and `desk new` (defaults to `"claude"`).
- **`default_worktree`**: Default state of the git worktree checkbox in `Alt+n` for Claude-like harnesses (`desk new` still uses `--worktree` explicitly).
- **`project_order`**: Optional custom ordering of projects in the Rail and Settings (also editable live with `J`/`K` or `Shift+↑/↓`); when set, `#1..#99` stream jump numbers follow this project order.
- **`project_colors`**: Optional palette overrides (`mint`, `blue`, `rose`, `amber`, `coral`, or `#RRGGBB`). Unlisted projects get a deterministic accent color.
- **`agent_order`**: Optional custom ordering of harnesses in `Alt+n` / `Alt+s` (also reorderable live in `Alt+n` with `<`/`>` or `Shift+←/→`; press `d` on the Agent field to set `default_agent`).
- **`harnesses.<name>`**: Override `extra_args`, `label`, or `tag` (up to 5 chars, e.g. `"⚡cl"`) on built-in harnesses, or plug in **any** CLI coding agent with declarative fields: `binary`, `prompt_flag` (e.g. `"-i"`, `"--prompt"`, `"--message"`), `resume_args` (e.g. `["--continue"]`, or `["--resume", "{conversation}"]` when paired with `claude_like: true` or `gemini_like: true`), `yolo_args`, `busy_pattern` (substring or `|`-separated footer hints), `switchable`, `env` (per-stream env vars), `wall_trim_bottom` (trailing lines to trim on Wall tiles), `claude_like` / `opencode_like` / `gemini_like` / `pi_like`, `exclusive_slot: "gpu"`, and `health_url`.
- **`sound`**: Optional subtle sonar notification bell when an agent finishes or waits for input (`enabled`, `volume`, and `background_only`). Plays via `paplay`/`pw-play`/`aplay` on Linux/WSL and `afplay` on macOS with zero external audio files.
- **`update_check`**: Optional 24h cached GitHub release check (defaults to `true`, never auto-installs; disable with `"update_check": false` in `config.json`, via Settings `Alt+,`, or `DESK_NO_UPDATE_CHECK=1`). Run `desk update` when you want to upgrade.
- **Safe by default**: Agents never launch with permission-bypass flags unless you explicitly pass `--yolo` on `desk new` or add flags to `extra_args` in your own `config.json`.

## Security & Privacy

- All stream state lives locally under `~/.local/state/desk` and `~/.config/desk`.
- `desk shell --cmd` rejects newline/carriage-return bytes in the CLI and strips them in `desk-ui`, staging commands into the shell prompt without sending `Enter`.
- No telemetry, no cloud account required.

## Comparison

| Tool | Model | Multi-harness | Skim preview | Live Wall & Splits | Companion shell handoff | Cross-harness switch |
| --- | --- | --- | --- | --- | --- | --- |
| Raw `tmux` | Manual windows/panes | Manual | No | Manual panes | Manual | Manual |
| `claude-squad` | TUI over tmux + git worktrees | Claude / Codex / Aider | Pane preview | Single preview | No | No |
| `aoe` (Agent of Empires) | TUI over tmux + sandboxes | Multi-agent | Pane preview | Single preview | No | No |
| **`agent-desk`** | Native Rust cockpit over tmux | `claude`, `codex`, `agy`, `opencode`, custom | Read-only frosted skim (preserves unread) | 2–3 live splits + live Wall + Git diff | Agent-triggered staged shell (`desk shell`) | Handoff between harnesses (`desk switch`) |

## License

Built by [Karim Mesallam](https://karimmesallam.com) · [MIT License](LICENSE)
