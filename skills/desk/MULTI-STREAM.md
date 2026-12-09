# Multi-stream supervision & Desk TUI reference

Consult this reference when supervising/autopiloting multiple Desk streams simultaneously, balancing work
across harnesses, or telling the user how to drive something in the Desk TUI (`desk`).

## Inspecting the fleet

Combine three read-only commands before acting on multiple streams:

```sh
desk ls --json --all      # every stream & outside tab: id, project, agent, state, dir, limit, runner
desk usage --json         # per-harness quotas, pace, alerts, active stream counts, gpu_holder
desk shell --list --json  # any pending companion-shell requests waiting on the user
```

Read a stream's live terminal before deciding whether it is stuck, waiting on approval, or ready for its next
step:

```sh
desk capture <project/stream> --lines 40
```

## Multi-stream supervision / autopilot loop

When the user puts you in charge of coordinating or autopiloting specific streams:

1. **Scope explicitly.** Operate only on the streams/projects named by the user. Treat every other stream in
   the fleet as read-only context.
2. **Observe before steering.** Capture the bottom 40 lines of each supervised stream (`desk capture`) and
   inspect `desk ls --json` so you know exact state (`working`, `idle`, `needs you`, `parked`, `agent exited`).
3. **Check quota before spawning or switching.** Run `desk usage --json`. Keep active work on harnesses with
   headroom (<75% used, pace not `Runs out early`). When a stream hits `limit` or approaches 90%, hand it to a
   fresh harness with `desk switch <stream> --to <claude|codex|agy> --note "<context>"`.
4. **Isolate concurrent edits.** Before starting a second live stream in the same project checkout, pass
   `--worktree` (Claude-like harnesses) or coordinate sequential turns so two agents never overwrite each
   other's working tree.
5. **Steer cleanly.** Send follow-up instructions via `handoff send <stream> [--reply|--ask]` (`--reply`
   gets a `desk reply` back at `hop 2/2`; `--ask` is read-only). Reserve `--now` for explicitly correcting
   a runaway turn.
6. **Escalate human-only boundaries immediately — never improvise around them:**
   - Local `sudo`, package installs, service restarts, or interactive logins → `desk shell <stream> --note "..." --cmd "..."`
     so the user gets a staged terminal right on that stream.
   - Async external actions (credentials, DNS, deploys, PR merges, sign-off) → Desk MCP `errand` / `ready`
     or report clearly to the user and pause that stream until confirmed.
7. **Keep the fleet tidy.** Rename drifting streams live (`desk rename <stream> <new-name>`), park finished
   streams you may resume (`desk park <stream>`), restore parked streams when work resumes (`desk restore <stream>`),
   and remove obsolete streams only with the user's approval (`desk rm <stream> --park`).

### Done criterion for a supervision pass

Every supervised stream is accounted for with its observed state, any directive/switch/shell request issued is
confirmed by command output, and any human blocker is explicitly surfaced to the user with the exact stream id.

## Lifecycle command cheat sheet

| Task | Command |
|------|---------|
| List / register project | `desk project` / `desk project <name> <folder> [--mkdir] [--runner tmux\|aoe]` |
| Start stream | `desk new <project> <stream> [--agent <a\>] [--worktree] [--yolo] -- "<brief>"` |
| Send directive / reply | `handoff send <stream> [--reply\|--ask\|--now] <<'EOF' ... EOF` / `desk reply "<msg>"` |
| Raw terminal input | `desk send <stream> [--interrupt] "<text>"` |
| Read live screen | `desk capture <stream> --lines 40` |
| Open companion shell | `desk shell [stream] --note "<why>" --cmd "<single-line cmd>"` |
| Clear pending shell request | `desk shell [stream\|all] --clear` |
| Check harness consumption | `desk usage [--json] [--refresh]` |
| Switch harness with handoff | `desk switch <stream> --to claude\|codex\|agy [--note "..."] [--now]` |
| Rename stream live | `desk rename <stream> <new-name>` |
| Park / restore / remove | `desk park <stream>` / `desk restore <stream>` / `desk rm <stream> --park` |
| Adopt outside Claude tab | `desk move <session-prefix> <project> [stream]` |

## Desk TUI (`desk`) shortcuts

- **Attention & navigation:** `Alt+a` next urgent (shell request → question → finished), `Alt+p` command
  palette, `Alt+w` Mission Control Wall, `Alt+b` / `Ctrl+Space s` focus Fleet Rail (`↑↓` read-only skim
  preview with frosted grey veil, `Enter` open, `Esc` return to active stream), `Alt+1..9` jump by stream
  number, `Alt+\` / `Alt+-` split views, `Alt+z` Zen zoom.
- **Projects & streams:** `Alt+N` (or `Ctrl+Space P`, Rail `P`, click `[+proj]`) new project, `Alt+n` new
  stream, `Alt+r` / `F2` live rename, `Alt+x` park/remove/move, `Alt+s` switch harness, `Alt+g` /
  `Ctrl+Space b` broadcast directive.
- **Companion shell & consumption:** `Alt+t` toggle per-stream Companion Shell, `Alt+y` (or click `[Paste]`)
  paste staged agent command without executing, `Alt+u` (or click top-bar meters) Harness Consumption modal
  (`r` live refresh, `s` switch harness), `Alt+d` live Git Diff drawer.
- **Escape & quit:** `Alt+Enter` raw tmux attach, `Alt+Shift+Q` quit TUI (all streams keep running).
