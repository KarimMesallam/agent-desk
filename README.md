# agent-desk (`desk`)

**Own the workspace. Swap the intelligence.**

`agent-desk` is an open-source Rust TUI cockpit and CLI that runs cloud coding agents (`claude`, `codex`, `agy`, `gemini`, `opencode`, `pi`) and local GPU models together over standard `tmux`. Every stream survives terminal closes, SSH drops, and restarts, on desktop or mobile (Termux over Tailscale). Quit the TUI anytime (`Alt+Shift+Q`) and all `tmux` sessions keep running untouched.

<p align="center">
  <img src="docs/assets/demo-cockpit.gif" alt="agent-desk cockpit demo: Quiet Linear fleet rail, clickable Markdown & code links, live Git Diff, read-only frosted skim preview, side-by-side split, Mission Control Wall, per-harness consumption limits, and Resume Past Chat" width="100%" />
</p>

## Why

Each AI CLI assumes it is the only agent you use, traps your work inside one provider's quota window, and ignores the local GPU on your desk. Running 4 to 10 coding agents across several repos quickly outgrows raw `tmux` tabs:

- You lose track of which agent is waiting on input, still working, or finished, especially across multiple connected devices.
- Switching an active task between harnesses when a subscription tightens or you want a second opinion means writing a manual summary and restarting by hand.
- Mixing cloud CLIs with local GPU models causes VRAM collisions unless something coordinates the local GPU slot.
- Agents that need a privileged or interactive command (`sudo`, `docker login`, `gh auth`, Windows UAC/`winget`) need a clean companion terminal in the right folder.
- Coordinating peer streams across repos turns you into a copy-paste courier.

`agent-desk` separates the workstream from the model provider. Your logins stay inside each official CLI on your own machine, and every session lives in plain `tmux` (`Alt+Enter` attaches directly to raw `tmux`).

## Features

- **Persistent tmux-backed streams (`<project>/<stream>`)**: `desk new`, `desk ls`, `desk park` / `desk restore` (press `r` on a stopped stream or `A` to bulk-restore all unparked streams after a reboot without stealing focus), `desk reload` (`F5` / `Ctrl+Space r` to restart the active harness in place on its saved conversation after updating skills/settings), `desk rename`, `desk send` (with `--interrupt`), and `desk paste` (bracketed-paste paths/text without submitting).
  - Hardened view isolation (`detach-on-destroy on` per `_desk_v_*` view + sync-time pane-ID tracking) ensures external `desk park`/`restore` never hijacks views even when your `~/.tmux.conf` sets `detach-on-destroy off`.
- **Flexible project organization**: register (`Alt+N` with 2-step `Enter` mkdir confirmation or `Alt+m` from any field), reorder (`J`/`K` or `Shift+↑/↓` in Rail or Settings — `#1..#99` stream jump numbers follow your custom project order), color-code, and safely unregister projects (`x` on a project header or `desk project <name> --remove`, never deleting files on disk).
- **Quiet Linear Fleet Rail & read-only skim preview**:
  - Streams needing you (pending shell request, held question, or newly finished turn) surface at the top under `NEEDS YOU`, with a left-aligned status gutter (`●` ask, `◐` working, `✓` done, `◌` parked), subtle `⌘` / `✉` cues, and a built-in sonar chime (distinct tones for finished vs waiting, active-client lease across multiple connected devices so chimes and auto-seen follow whichever device you are actively using, routed to Android over SSH bridge, muteable via `Alt+p` or `config.json`).
  - Press `Alt+b` and arrow through the rail (`↑`/`↓`) to **skim** running streams live with a slate-grey preview overlay without marking unread streams as read. Press `Esc` to snap back to your active stream, or `Enter` to open.
- **Cross-stream peer talk (`handoff send --reply|--ask`, `desk reply`)**:
  - Ask another stream for a bounded task (`--reply`) or a no-edit answer (`--ask`). Read-only behavior relies on the receiving agent. Use `desk reply --request ID "answer"` when more than one request is waiting.
  - Peer conversations allow one request and one reply. The Inspector shows pending work. Press `X` to cancel while it is still pending. An idle stream or a standalone send may receive the message immediately.
- **Embedded multilingual Voice Notes (`F6` / `Ctrl+Space m`)**:
  - Push-to-talk voice transcription into the active agent prompt via local OpenAI-compatible Whisper (`provider: "whisper-local"`, `whisper_url`, keeping audio completely on your machine) or Gemini (OpenRouter or Google AI Studio), tuned for verbatim multilingual code-switching with a 16-bit PCM silence gate.
  - Works on Linux (PulseAudio/ALSA), macOS (AVFoundation), WSL2 (native Windows DirectShow mic via `ffmpeg.exe` + live **Input device** picker in `Settings -> [5] Voice`), and Android Termux (`termux-microphone-record`).
- **Mobile & handheld SSH companion (`<85` cols)**:
  - Automatic edge-to-edge compact layout with a tappable top-bar `Streams`/`Zen` toggle and `● Next` button, forgiving touch sidebar-border drag, and a zero-SIGWINCH bottom Fleet overlay drawer.
  - The optional Termux bridge opens links and fetches screenshots over SSH. Pair the device with `scripts/termux-setup.sh`. Share uploads require an explicit destination.
- **Resume past chats into Desk (`Alt+o` / `desk chats` / `desk adopt`)**:
  - Browse and filter saved conversations across **Claude Code**, **Antigravity (`agy`)**, **Codex**, **Gemini CLI**, and **Pi** by project or keyword, customize the stream name or compatible harness, and resume any past session straight into a persistent Desk stream.
- **Multi-pane cockpit**:
  - Focus mode, Side-by-side (`Alt+\`, up to 3 live PTYs), Top/Bottom split (`Alt+-`), Zen zoom (`Alt+z`, hiding bottom shortcut guides and outer borders; Focus mode also hides them on compact/short screens), and a live multi-terminal **Mission Control Wall** (`Alt+w`).
  - Right Inspector (`Alt+i`) with live Git status, clickable `CHANGED DOCS`, Held Question cards (`1–9` answer, `x` dismiss), Queued Directive cards (`X` cancel), unified diff, and recent commits (`Alt+d`).
  - Per-stream **Companion Shell** drawer (`Alt+t`) opening in the active stream's working directory, plus `desk shell --windows` (`-W`) on WSL2 to run or stage native Windows PowerShell commands (`winget`, UAC elevation).
- **Safe agent-triggered companion terminal (`desk shell`)**:
  - Agents can request a human-operated terminal via `desk shell --cmd "..." --note "..."` (or the `open_terminal` MCP tool, which is always staging-only).
  - By default, commands stay in a banner until you press `Alt+y` or click Paste, check the prompt is empty, and press Enter. For non-sensitive commands, the CLI also supports `--run` (auto-paste + Enter once the prompt is ready, blocking `sudo`, `git push`, `rm -rf`, and similar sensitive commands) and `--close` (auto-close the drawer after confirmed `--on-done`/`--expect` output delivery).
- **Cross-harness handoff (`desk switch` / `desk fork`) & live consumption (`desk usage` / `Alt+u`)**:
  - Hand off or branch a stream between `claude`, `codex`, `agy`, and custom `claude_like` / `agy_like` harnesses using an inspectable local Markdown handoff digest (`Alt+s`).
  - Live usage table and top-bar pills across Claude (`get_usage`), Codex (`codex app-server` `account/rateLimits/read`), and Gemini (`agy /usage`), plus shared-plan tracking for custom `agy_like`/`claude_like`/`codex_like` harnesses, exclusive local-GPU slot scheduling, and HTTP `health_url` status checks.
- **Terminal polish & clickable links/images**:
  - Clickable HTTP/HTTPS URLs (including indented soft-wrapped URLs across narrow mobile rows), image files (`.png`, `.jpg`, `.webp`, `.gif`, `.bmp`, `.svg`), Markdown docs (`.md` highlighted in mint), and relative/absolute code & text files (`:line` and `#L42-L55` anchors).
  - Live tmux copy-mode guard: shows a coral `SCROLLING (copy-mode · type or q to return)` Stage badge and automatically cancels copy-mode via `tmux send-keys -X cancel` on typing/paste so input is never silently swallowed.
  - Drag/double-click/triple-click logical UTF-8 copy via OSC 52 (`pbcopy` on macOS, `tmux load-buffer` when nested), and UAX #9 BiDi/RTL reordering for mixed Arabic/Hebrew + code diffs without double-reversing native-BiDi harnesses.
- **Bundled agent skill (`skills/desk/`)**:
  - Teaches your coding agents how to request a companion terminal (`desk shell`), delegate and reply across peer streams (`handoff send --reply|--ask`, `desk reply`), check usage limits, and coordinate multi-stream workflows.

## Peer-Stream Talk, Voice Notes & Project Setup

Delegate read-only questions (`--ask`) or bounded tasks (`--reply`) across streams with a hard `hop <= 2` guard and cancellation for pending requests in Inspector Overview, configure embedded local Whisper or Gemini voice notes (`Settings -> [5] Voice`), and register new projects with 2-step `Enter` mkdir confirmation (`Alt+N`).

<p align="center">
  <img src="docs/assets/demo-peer-voice.gif" alt="agent-desk peer-stream talk, queued directive cancel, voice notes settings, and New Project mkdir confirmation demo" width="100%" />
</p>

## Mobile & Termux SSH Companion

SSH from Termux over Tailscale to get an automatic `<85`-column edge-to-edge layout with 1-tap `≡ Streams` & `● Next` buttons, a zero-SIGWINCH bottom Fleet overlay, indented soft-wrapped Tailscale HTTPS links, `Alt+v` screenshot pull, and routed sonar bells.

<p align="center">
  <img src="docs/assets/demo-mobile.gif" alt="agent-desk mobile compact layout demo: edge-to-edge stream, wrapped clickable Tailscale URLs, zero-SIGWINCH bottom overlay drawer, and narrow command palette" width="540" />
</p>

## Agent-Triggered Companion Shell (`desk shell`)

An agent can ask you to run an interactive command with `desk shell` or the `open_terminal` MCP tool. Check the banner, make sure the prompt is empty, then paste with `Alt+y` and press Enter yourself.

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
- Optional: `ffmpeg` (or `ffmpeg.exe` on WSL2) for embedded Voice Notes; Termux + `scripts/termux-setup.sh` for Android mobile bridge

## Install

### Homebrew (macOS / Linux)

```bash
brew install KarimMesallam/tap/agent-desk
```

### Prebuilt release (Linux / macOS / WSL2, no Rust toolchain needed)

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

Fresh installs use a private tmux socket recorded in the Desk state directory. An existing registry keeps its socket. To load the global Desk bindings on a shared server, explicitly set `DESK_SHARED_TMUX_CONFIG=1`. `DESK_TMUX_SOCKET` overrides the saved socket. Use `desk doctor` to check the selection and diagnose malformed configuration.

`--worktree` creates or verifies a separate Git checkout under `.claude/worktrees/`. Unsupported harnesses refuse that option. Desk keeps the worktree and branch after stream removal. Paused switches require supported planning or read-only flags. `--carry-on` requests normal operation. Answer folder trust prompts yourself.

### Optional: Android Termux mobile companion

Inside Termux on Android (with SSH access to your workstation over Tailscale):

```bash
curl -fsSL https://raw.githubusercontent.com/KarimMesallam/agent-desk/main/scripts/termux-setup.sh | bash -s -- my-workstation
```

Setup pairs the phone and host over SSH. The token files are `~/.config/desk/bridge-token` on the phone and `~/.local/state/desk/bridge-token` on the host. For a custom Desk home, place the host token there. Restart the bridge after rotating or removing the token. To revoke access, stop the bridge, remove both tokens, and pair again. `DESK_BRIDGE_TOKEN` overrides the corresponding file. Only enable `DESK_BRIDGE_ALLOW_UNPAIRED=1` if all processes with access to the forwarded port are trusted.

Set `DESK_SHARE_STREAM=project/stream` in the Termux share environment. The share helper copies files to the host under `~/.local/state/desk/uploads/` until you delete them. It pastes the path without pressing Enter.

### Clean uninstall

```bash
desk uninstall --dry-run   # preview every change first
desk uninstall             # removes only hooks, skills, and symlinks Desk added
desk uninstall --purge     # also removes Desk config and known state files. Review remaining files manually.
```

`desk uninstall` reads `~/.config/desk/install-manifest.json` and removes **only** what Desk itself added: it pops only the `"agent-desk"` key from `~/.gemini/config/hooks.json` (preserving all your other hooks and deleting the file only if empty), leaves pre-existing custom skills untouched, and never touches unrelated binaries or running tmux sessions.

### Start the cockpit

```bash
desk new myapp feat --agent claude --worktree
desk ui
```

## Keybindings (`desk-ui`)

> **macOS tip:** Enable **"Use Option as Meta / Esc+"** in your terminal emulator (Terminal.app, iTerm2, Ghostty, WezTerm, Kitty) so `Alt+` shortcuts don't insert special characters — or use the `Ctrl+Space` leader equivalents (`Ctrl+Space` followed by `s`, `w`, `a`, `t`, `m`, `v`, `o`, `u`, `,`, `1..99`).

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
| `Alt+i` / `Alt+d` | Toggle Right Inspector (`1–9` answer question, `x` dismiss question, `X` cancel queued directive) / Live Git Diff |
| `Alt+t` / `Ctrl+Space t` | Toggle Companion Shell (`Alt+y` pastes staged agent command) |
| `F6` / `Ctrl+Space m` | Push-to-talk multilingual Voice Note (transcribes & pastes into active prompt) |
| `Alt+v` / `Ctrl+Space v` | Pull latest Android screenshot over Termux SSH bridge into active stream |
| `Alt+c` / `Ctrl+Space c` | Clear current prompt safely (multiline-aware; works while agent is Working; never exits an empty agent) |
| `F5` / `Ctrl+Space r` | Reload active harness in place on its saved conversation |
| `Alt+u` / `Ctrl+Space u` | Harness Consumption & Limits modal (`r` live probe) |
| `Alt+,` / `Ctrl+Space ,` | Settings modal (General, Interface & Files, Harnesses, Projects & Status, Voice) |
| `Alt+n` / `Alt+N` | New stream or, in an empty workspace, first project / New project |
| `Alt+o` / `Ctrl+Space o` | Resume past chat (Claude, `agy`, Codex, Gemini CLI, Pi) into a Desk stream |
| `Alt+r` / `F2` | Rename current stream live (zero agent restart) |
| `Alt+s` | Switch harness (`claude` <-> `codex` <-> `agy` <-> custom `claude_like` / `agy_like`) with handoff |
| `Alt+g` / `Ctrl+Space b` | Broadcast directive to stream, project, or all live streams |
| `Alt+x` | Close modal (Park / Remove / End / Move) |
| `Click` / `Ctrl+Click` | Open any URL (including wrapped mobile URLs), image, `.md` doc, or file path (`:line` / `#L42`) |
| `Alt+Enter` | Escape hatch to raw `tmux attach` |
| `Alt+Shift+Q` | Quit cockpit (all tmux streams stay alive) |
| `Alt+?` | Full shortcut help |

Keys reserved for the active agent (never intercepted): `Ctrl+C`, `Ctrl+D`, `Ctrl+B`, `Ctrl+R`, `Ctrl+O`, `Alt+m` (outside modals), `Shift+Enter`, `Shift+Tab`, `Esc`.

## CLI Reference

```bash
desk init [--project NAME DIR] [--no-agy-hooks] [--no-skill]  # First-time setup
desk update [--check] [--version vX.Y.Z]                      # Check for or install a newer release
desk --version                                                # Show installed agent-desk version
desk uninstall [--dry-run] [--purge] [--keep-bins]            # Surgical uninstall
desk project NAME DIR [--mkdir]                               # Register a project folder
desk project NAME --remove                                    # Unregister a project from Desk (files untouched)
desk new PROJECT STREAM [--agent claude] [--worktree] [--yolo] [-- <prompt>]
desk chats [PROJECT] [--agent claude|agy|codex|gemini|pi] [--json]
desk adopt ID PROJECT [STREAM] [--agent claude|agy|codex|gemini|pi]
desk ls [--json]                                              # Fleet status & unread finished marks
desk ui                                                       # Launch the Rust TUI cockpit
desk attach STREAM                                            # Attach raw tmux to a stream
desk send STREAM "message" [--interrupt]                      # Steer a running stream
desk paste --stream STREAM "text"                           # Bracketed-paste without pressing Enter
desk reply [--stream STREAM] "summary"                        # Reply to a peer --reply/--ask directive (hop 2/2)
desk shell [--cmd "..."] [--note "..."] [--windows] [--run] [--close]  # Open companion shell (stages by default; --run executes non-sensitive cmds)
desk usage [--json] [--refresh]                               # Per-harness consumption & limits
desk switch STREAM --to codex [--note "..."]                  # Hand off conversation between harnesses
desk fork STREAM --to codex [--worktree] [--note "..."]       # Branch conversation into a new stream (keeps source alive)
desk park STREAM / desk restore STREAM                        # Stop & resume later on saved conversation
desk park --inactive [--dry-run] / desk restore --all         # Bulk park idle streams to free RAM, or wake all parked streams
desk bind STREAM SESSION_ID                                  # Resolve ambiguous Codex, agy or OpenCode sessions
desk reload STREAM [--force]                                  # Restart harness in place on saved conversation
desk rename STREAM NEW_NAME                                   # Live rename without restarting the agent
desk rm STREAM [--park]                                       # Forget stream (files & history stay on disk)
```

Cross-stream helper (installed via `skills/desk/scripts/handoff`):

```bash
handoff list                                                  # One-line table of all streams & tabs
handoff send TARGET [--reply | --ask] < brief.txt             # Ask for a task or a no-edit answer
handoff reply --request ID "answer"                           # Reply to that specific request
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
  },
  "voice": {
    "enabled": true,
    "provider": "openrouter",
    "save_samples": false,
    "auto_vocab": false,
    "model": "google/gemini-3.8-flash",
    "language": "auto"
  }
}
```

- **`owner`**: Name used in handoff notes (defaults to `"User"`).
- **`default_agent`**: Default harness selected in `Alt+n` and `desk new` (defaults to `"claude"`).
- **`default_worktree`**: Default state of the git worktree checkbox in `Alt+n` for Claude-like harnesses (`desk new` still uses `--worktree` explicitly).
- **`project_order`**: Optional custom ordering of projects in the Rail and Settings (also editable live with `J`/`K` or `Shift+↑/↓`); when set, `#1..#99` stream jump numbers follow this project order.
- **`project_colors`**: Optional palette overrides (`mint`, `blue`, `rose`, `amber`, `coral`, or `#RRGGBB`). Unlisted projects get a deterministic accent color.
- **`agent_order`**: Optional custom ordering of harnesses in `Alt+n` / `Alt+s` (also reorderable live in `Alt+n` with `<`/`>` or `Shift+←/→`; press `d` on the Agent field to set `default_agent`).
- **`harnesses.<name>`**: Override `extra_args`, `label`, or `tag` (up to 5 chars, e.g. `"⚡cl"`) on built-in harnesses, or plug in any CLI coding agent with declarative fields: `binary`, `prompt_flag` (e.g. `"-i"`, `"--prompt"`, `"--message"`), `resume_args` (e.g. `["--continue"]`, or `["--resume", "{conversation}"]` when paired with `claude_like: true` or `gemini_like: true`), `yolo_args`, `busy_pattern` (substring or `|`-separated footer hints), `switchable`, `env` (per-stream env vars), `wall_trim_bottom` (trailing lines to trim on Wall tiles), `claude_like` / `agy_like` / `opencode_like` / `gemini_like` / `pi_like`, `exclusive_slot: "gpu"`, and `health_url`.
- **`sound`**: Optional subtle sonar notification bell when an agent finishes or waits for input (`enabled`, `volume`, and `background_only`). Plays via `paplay`/`pw-play`/`aplay` on Linux/WSL, `afplay` on macOS, or routes to Android over the Termux SSH bridge with zero external audio files.
- **`voice`**: Embedded push-to-talk voice notes (`enabled`, `provider`: `whisper-local`, `openrouter`, or `gemini`, `whisper_url` for local OpenAI-compatible Whisper servers, `model`, `api_key` saved with `0600` perms or read from `OPENROUTER_API_KEY`/`GEMINI_API_KEY`, `input_device`, `language`, `auto_send`, `max_seconds`).
- **`update_check`**: Optional 24h cached GitHub release check (defaults to `true`, never auto-installs; disable with `"update_check": false` in `config.json`, via Settings `Alt+,`, or `DESK_NO_UPDATE_CHECK=1`). Run `desk update` when you want to upgrade.
- **Safe by default**: Agents never launch with permission-bypass flags unless you explicitly pass `--yolo` on `desk new` or add flags to `extra_args` in your own `config.json`.

## Security & Privacy

- All stream state lives locally under `~/.local/state/desk` and `~/.config/desk` (`config.json` with saved voice keys stays `0600`).
- `desk shell` queues each command separately. After checking the terminal, use `Alt+y` to paste the displayed command once. Dismiss the banner to review the next one.
- Connected peer sends wait when an agent is busy or waiting for input. An idle agent may receive a message immediately. Only pending work can be cancelled. Standalone `desk send` goes directly to the terminal.
- When `DESK_HOME` is set, clients use standalone mode unless `DESK_URL` is explicitly configured. The default server URL for the ordinary home is `http://127.0.0.1:4475`.

### What leaves the machine

| Feature | Recipient and inputs | Local storage |
| --- | --- | --- |
| Voice recording | `whisper-local` sends audio and optional vocabulary hints to your configured `whisper_url` endpoint (for example `http://127.0.0.1:2023/v1/audio/transcriptions`). Cloud providers (`openrouter` or `gemini`) receive audio and the prompt, including vocabulary hints. | `voice.save_samples` defaults to false. Enabling it retains up to five recordings plus transcripts and diagnostics. Use `desk voice clear` to remove saved samples. |
| Project vocabulary | `desk voice vocab PROJECT --refresh` sends project metadata, instructions, filenames and commit subjects to OpenRouter. `voice.auto_vocab` enables background refresh. Both require an OpenRouter key. | Vocabulary terms stay in the Desk state directory. Auto-refresh is off by default. |
| Companion shell | A requested watch can forward command output to the stream's agent and its provider. `Alt+e` can also send visible output. Treat the output as shared even when redaction is enabled. | Check the prompt is empty before pasting. Editing a staged command before Enter cancels its watch. Automatic sharing requires a staged command and an integrated shell. Desk withholds automatic output unless it sees the same agent launch idle. Use `Alt+e` when the agent is ready. Avoid secrets in watched output. |
| Connected handoff | `DESK_HANDOFF_SUMMARY=1` lets DeepSeek via OpenRouter summarize the transcript digest, questions, errands and a reminder to review pending directives. Otherwise Desk builds a local handoff. | The Markdown handoff persists under `handoffs/`. |
| Connected decisions | `DESK_SECOND_OPINION=1` sends held questions and context to Gemini. `DESK_DIRECTIVE_SUMMARY=1` lets DeepSeek via OpenRouter summarize long directives. | The server keeps requests and directives in its database. Silence never approves a question. Only a matching user-created rule can answer automatically. |
| Ask Desk and project goals | Ask Desk sends questions and selected context to the model you choose. Connected goal generation can send project plans, tracker items and commit evidence to DeepSeek via OpenRouter. | The server stores chats and goals. These are separate from the three opt-in summary and review settings. |

Connected server features require a separate server installation. The public Core distribution contains only the client. Voice model availability and rates depend on your provider and model selection.

Provider retention depends on your account and provider settings. Removing local files does not delete remote records. Set connected options in the server environment. Restart the server during your next maintenance window for changed settings to take effect.

## Comparison

| Tool | Model | Multi-harness | Skim preview | Live Wall & Splits | Companion shell & Peer talk | Mobile & Voice |
| --- | --- | --- | --- | --- | --- | --- |
| Raw `tmux` | Manual windows/panes | Manual | No | Manual panes | Manual | Raw SSH |
| `claude-squad` | TUI over tmux + git worktrees | Claude / Codex / Aider | Pane preview | Single preview | No | No |
| `aoe` (Agent of Empires) | TUI over tmux + sandboxes | Multi-agent | Pane preview | Single preview | No | No |
| **`agent-desk`** | Native Rust cockpit over tmux | `claude`, `codex`, `agy`, `opencode`, `gemini`, `pi`, custom | Read-only frosted skim (preserves unread) | 2–3 live splits + live Wall + Git diff | Staged/guarded shell (`desk shell` + WSL PowerShell), `desk switch`, peer `handoff`/`desk reply` (`hop <= 2`) | Compact Termux layout, Tailscale HTTPS links, `Alt+v` screenshot pull, `F6` local Whisper or Gemini voice notes |

## Planned Native Mobile App & Team Rollouts

The CLI, Rust TUI, `tmux` cockpit, local GPU scheduling, local handoffs, companion shell, and Termux SSH view in this repository are MIT open source.

- **Native iOS & Android App (planned):** Zero-login remote cockpit paired with `desk pair` QR codes over Direct/Tailscale or an end-to-end encrypted relay where credentials, source code, and prompts stay on your machine. Join the waitlist at [agent-desk.sh](https://agent-desk.sh).
- **For Engineering Teams:** Fixed-scope hybrid multi-agent rollouts and provider-continuity audits via [karimmesallam.com](https://karimmesallam.com).

## Contributing & License

See [CONTRIBUTING.md](CONTRIBUTING.md). Built by [Karim Mesallam](https://karimmesallam.com) · [MIT License](LICENSE).
