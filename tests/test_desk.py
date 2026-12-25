"""The parts of desk that decide things without touching tmux or an agent."""

import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path
from typing import ClassVar
from unittest import mock

_loader = importlib.machinery.SourceFileLoader(
    "desk", str(Path(__file__).resolve().parent.parent / "bin" / "desk")
)
_spec = importlib.util.spec_from_loader("desk", _loader)
desk = importlib.util.module_from_spec(_spec)
_loader.exec_module(desk)


class Names(unittest.TestCase):
    def test_a_stream_is_its_project_and_its_own_name(self):
        self.assertEqual(
            desk.stream_id("acme", "ui-redesign"), "acme/ui-redesign"
        )

    def test_a_release_number_is_a_fine_stream_name(self):
        self.assertEqual(
            desk.stream_id("webapp", "release-8.3.0"), "webapp/release-8.3.0"
        )

    def test_names_tmux_or_a_path_would_misread_are_refused(self):
        for bad in ("", "Has Space", "a/b", "a:b", "-leading", "UPPER", "x" * 60):
            with self.assertRaises(desk.Refused):
                desk.stream_id("acme", bad)
            with self.assertRaises(desk.Refused):
                desk.stream_id(bad, "ok")

    def test_a_slip_of_a_known_worktree_name_is_caught(self):
        known = ["jev-inbox", "perf-server", "ui-redesign"]
        self.assertEqual(desk.near_miss("per-server", known), "perf-server")
        self.assertEqual(desk.near_miss("ui-redesing", known), "ui-redesign")
        self.assertIsNone(desk.near_miss("perf-server", known))
        self.assertIsNone(desk.near_miss("release-8.3.0", known))

    def test_tmux_is_given_a_name_without_its_own_marks(self):
        self.assertEqual(desk.tmux_name("webapp/release-8.3.0"), "webapp/release-8_3_0")


class Commands(unittest.TestCase):
    SID = "11111111-2222-3333-4444-555555555555"

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        patch = mock.patch.dict(os.environ, {"DESK_HOME": self.tmp.name})
        patch.start()
        self.addCleanup(patch.stop)

    def test_a_new_claude_stream_is_given_its_conversation_id_and_name(self):
        self.assertEqual(
            desk.agent_command("claude", self.SID, "ee/x", False, None, []),
            ["claude", "--session-id", self.SID, "--name", "ee/x"],
        )

    def test_a_restored_claude_stream_resumes_that_conversation(self):
        self.assertEqual(
            desk.agent_command("claude", self.SID, "ee/x", True, "x", []),
            ["claude", "--resume", self.SID, "--name", "ee/x"],
        )

    def test_a_worktree_is_asked_for_only_when_the_stream_starts(self):
        self.assertIn(
            "--worktree", desk.agent_command("claude", self.SID, "ee/x", False, "x", [])
        )

    def test_custom_harness_and_extra_args_come_from_config_json(self):
        desk.write_json(
            desk.user_config_file(),
            {
                "harnesses": {
                    "local-llm": {
                        "binary": "claude-local",
                        "claude_like": True,
                        "worktree": True,
                        "exclusive_slot": "gpu",
                    },
                    "agy": {"extra_args": ["--custom-flag"]},
                }
            },
        )
        cmd = desk.agent_command("local-llm", self.SID, "ee/x", False, "x", [])
        self.assertEqual(cmd[0], "claude-local")
        self.assertIn("--worktree", cmd)
        self.assertEqual(
            desk.agent_command("agy", self.SID, "ee/x", True, None, []),
            ["agy", "--conversation", self.SID, "--custom-flag"],
        )

    def test_yolo_flag_is_opt_in_and_safe_by_default(self):
        self.assertEqual(
            desk.agent_command("agy", None, "ee/x", False, None, []),
            ["agy"],
        )
        self.assertEqual(
            desk.agent_command("agy", None, "ee/x", False, None, [], yolo=True),
            ["agy", "--dangerously-skip-permissions"],
        )
        self.assertIn(
            "--dangerously-skip-permissions",
            desk.agent_command("claude", self.SID, "ee/x", False, None, [], yolo=True),
        )
        self.assertEqual(
            desk.agent_command("codex", None, "ee/x", False, None, [], yolo=True),
            ["codex", "--full-auto"],
        )

    def test_codex_and_agy_resume_their_own_conversation_by_id(self):
        self.assertEqual(
            desk.agent_command("codex", None, "ee/x", False, None, []), ["codex"]
        )
        self.assertEqual(
            desk.agent_command("codex", self.SID, "ee/x", True, None, []),
            ["codex", "resume", self.SID],
        )
        self.assertEqual(
            desk.agent_command("agy", self.SID, "ee/x", True, None, []),
            ["agy", "--conversation", self.SID],
        )
        # an id that was never found starts afresh rather than picking the most recent conversation
        self.assertEqual(
            desk.agent_command("codex", None, "ee/x", True, None, []), ["codex"]
        )
        self.assertEqual(
            desk.agent_command("agy", None, "ee/x", True, None, []),
            ["agy"],
        )
        self.assertEqual(
            desk.agent_command("opencode", self.SID, "ee/x", True, None, []),
            ["opencode", "--session", self.SID],
        )
        self.assertEqual(
            desk.agent_command("opencode", None, "ee/x", True, None, []),
            ["opencode", "--continue"],
        )

    def test_a_first_prompt_goes_where_each_harness_takes_it(self):
        self.assertEqual(
            desk.agent_command("claude", self.SID, "ee/x", True, None, [], "Read it")[
                -1
            ],
            "Read it",
        )
        self.assertEqual(
            desk.agent_command("codex", self.SID, "ee/x", True, None, [], "Read it"),
            ["codex", "resume", self.SID, "Read it"],
        )
        self.assertEqual(
            desk.agent_command("agy", None, "ee/x", False, None, [], "Read it"),
            ["agy", "-i", "Read it"],
        )

    def test_each_harness_reads_in_its_own_read_only_mode(self):
        def read_only(agent, conversation=None, resume=False):
            return desk.agent_command(
                agent,
                conversation,
                "ee/x",
                resume,
                None,
                desk.READ_ONLY[agent],
                "Read it",
            )

        self.assertEqual(
            read_only("agy"),
            [
                "agy",
                "--mode",
                "plan",
                "-i",
                "Read it",
            ],
        )
        self.assertEqual(
            read_only("claude", self.SID),
            ["claude", "--session-id", self.SID, "--name", "ee/x"]
            + ["--permission-mode", "plan", "Read it"],
        )
        self.assertEqual(
            read_only("codex", self.SID, resume=True),
            ["codex", "resume", self.SID, "--sandbox", "read-only"]
            + ["--ask-for-approval", "never", "Read it"],
        )

    def test_what_follows_the_dashes_goes_to_the_agent_as_it_is(self):
        self.assertEqual(
            desk.agent_command(
                "claude", self.SID, "ee/x", False, None, ["--model", "m"]
            )[-2:],
            ["--model", "m"],
        )

    def test_an_unknown_agent_is_refused(self):
        with self.assertRaises(desk.Refused):
            desk.agent_command("emacs", self.SID, "ee/x", False, None, [])

    def test_the_pane_keeps_a_shell_after_the_agent_exits(self):
        line = desk.pane_command(["claude", "--name", "it's"])
        self.assertIn("-ic", line)
        self.assertIn("the agent exited", line)
        self.assertIn("exec", line)


class States(unittest.TestCase):
    ENTRY: ClassVar[dict] = {
        "id": "ee/x",
        "history": [desk.segment("claude", "s1")],
        "parked": False,
    }
    RUNNING: ClassVar[dict] = {"attached": False, "command": "claude"}
    SHOWN: ClassVar[dict] = {"attached": True, "command": "claude"}

    def test_a_pane_back_at_the_shell_means_the_agent_exited(self):
        shell = Path(os.environ.get("SHELL") or "/bin/sh").name
        at_shell = {"attached": False, "command": shell}
        self.assertEqual(
            desk.state_of(self.ENTRY, {"ee/x": at_shell}, {"s1": {"status": "busy"}}),
            ("agent exited", ""),
        )

    def test_a_stream_with_no_tmux_session_is_down_or_parked(self):
        self.assertEqual(desk.state_of(self.ENTRY, {}, {}), ("down", ""))
        self.assertEqual(
            desk.state_of({**self.ENTRY, "parked": True}, {}, {}), ("parked", "")
        )

    def test_an_open_stream_the_agent_does_not_report_is_just_open(self):
        self.assertEqual(
            desk.state_of(self.ENTRY, {"ee/x": self.RUNNING}, {}), ("open", "")
        )

    def test_the_agent_s_own_status_is_shown_and_waiting_wins(self):
        self.assertEqual(
            desk.state_of(self.ENTRY, {"ee/x": self.SHOWN}, {"s1": {"status": "busy"}}),
            ("busy", "yes"),
        )
        self.assertEqual(
            desk.state_of(
                self.ENTRY,
                {"ee/x": self.RUNNING},
                {"s1": {"status": "waiting", "waitingFor": "input needed"}},
            ),
            ("needs you: input needed", ""),
        )


class WorkingOnScreen(unittest.TestCase):
    """Codex and agy do not report their state: Desk reads it off the screen."""

    AGY_QUEUED = (
        "● Ran 2 commands (+1 · ps aux)\n"
        "⣽  Running command... 2s\n"
        "└ Tip: Use /fork to branch the conversation from an earlier point.\n"
        "▸ you can have read access to supabase (alt+m to send immediately)\n"
        "────────────\n>\n────────────\n"
        "  Press up to edit queued messages\n"
    )
    AGY_IDLE = (
        "● Ran (date) (ctrl+o to expand)\n  I created note.txt containing hi.\n"
        "────────────\n>\n────────────\n"
        "? for shortcuts              auto · Gemini 4 Argon · high\n"
    )

    def test_agy_is_working_while_its_mark_turns_even_with_a_message_queued(self):
        self.assertTrue(desk.busy_on_screen("agy", self.AGY_QUEUED))
        self.assertTrue(
            desk.busy_on_screen(
                "agy", "⢿  Thinking about the plan\n>\n  esc to cancel\n"
            )
        )
        self.assertTrue(desk.busy_on_screen("agy", "● Editing\n>\n  esc to cancel\n"))

    def test_agy_waiting_on_a_command_it_started_is_working_with_no_mark_turning(self):
        waiting = (
            "     ○ Judge candidates and compile findings report\n"
            "▸ Create a plan and let me approve it first (alt+m to send immediately)\n"
            "────────────\n>\n────────────\n"
            "  ● [21:44:44] RND=/home/k/scratch/rnd run_one()\n"
            "────────────\n"
            "  Press up to edit queued messages\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", waiting))
        # A queued message counts as active work; background shell commands alone stay idle so
        # finished turns notify even when dev servers keep running in the tray.
        background = "● Done so far.\n────\n>\n────\n  ● [21:44:44] bun run eval\n────\n? for shortcuts\n"
        self.assertFalse(desk.busy_on_screen("agy", background))
        self.assertTrue(desk.busy_on_screen("agy", background, commands=True))
        queued = "▸ and then run the tests (alt+m to send immediately)\n────\n>\n────\n"
        self.assertTrue(desk.busy_on_screen("agy", queued))

    AGY_COMMANDS_ONLY = (
        "  Waiting for the referee to finish.\n"
        "────\n>\n────\n"
        "  ● [22:50:35] python3 -m http.server 8742 --bind 127.0.0.1 running\n"
        "  ● [22:50:36] cd /site && npx astro dev --port 4321 running\n"
        "  ● [22:40:00] make compare STAGE=s1 · done\n"
        "────\n"
        "? for shortcuts      auto · Gemini 4 Neon · xhigh · 2 task(s) · /tasks\n"
    )

    def test_agy_commands_left_in_the_background_do_not_hold_stream_busy(self):
        # Background dev servers / tasks alone do not keep the stream in Working mode.
        self.assertFalse(desk.busy_on_screen("agy", self.AGY_COMMANDS_ONLY))
        self.assertTrue(desk.busy_on_screen("agy", self.AGY_COMMANDS_ONLY, commands=True))
        self.assertEqual(
            desk.agy_background_commands(self.AGY_COMMANDS_ONLY),
            [
                "python3 -m http.server 8742 --bind 127.0.0.1",
                "cd /site && npx astro dev --port 4321",
            ],
        )
        # state_of transitions to idle once agy's turn finishes, even with servers in the tray.
        entry = {"id": "acme/dev", "history": [desk.segment("agy", "ag-1")]}
        self.assertEqual(
            desk.state_of(
                entry,
                {"acme/dev": {"pane": "%1", "attached": False, "command": "agy", "screen": self.AGY_COMMANDS_ONLY}},
                {},
            ),
            ("idle", ""),
        )
        # Its own turn, a queued message, or a subagent is still Working.
        for working in (
            self.AGY_COMMANDS_ONLY.replace("? for shortcuts", "esc to cancel"),
            "▸ and then run the tests (alt+m to send immediately)\n" + self.AGY_COMMANDS_ONLY,
            self.AGY_COMMANDS_ONLY.replace(
                "  ● [22:40:00] make compare STAGE=s1 · done",
                "  ● Agent(self: Auditor) · Gemini 4 Neon  Running command · 7m5s",
            ),
            self.AGY_COMMANDS_ONLY.replace("2 task(s)", "1 subagent(s) · 2 task(s)"),
        ):
            self.assertTrue(desk.busy_on_screen("agy", working), working)

    def test_agy_at_rest_is_idle_and_a_drawing_further_up_is_not_work(self):
        self.assertFalse(desk.busy_on_screen("agy", self.AGY_IDLE))
        logo = "⣿⣿ a drawing in dots\n" + "\n".join(f"line {n}" for n in range(14))
        self.assertFalse(desk.busy_on_screen("agy", logo + "\n" + self.AGY_IDLE))

    def test_agy_active_subagents_swarms_and_footer_counts_are_busy(self):
        # Exact live capture shape when agy's parent turn waits on a background subagent:
        # `esc to cancel` reverts to `? for shortcuts`, while tray + footer show the subagent.
        subagent_waiting = (
            "  Waiting on the full codebase audit stream to finish.\n"
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "  ● Agent(self: Full Codebase Auditor) · Gemini 4 Neon  Running command · 7m5s\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · xhigh · 1 subagent(s)\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", subagent_waiting))

        # Tray row alone (e.g. narrow 62-col mobile pane where footer truncated `1 subagent(s)`).
        tray_only_narrow = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "  ● Agent(self: Full Codebase Auditor) · Gem…\n"
            "────────────────────────────────────────\n"
            "? for shortcuts         auto · Gemini 4\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", tray_only_narrow))

        # Focused/selected tray row with cursor glyph (including extra padding after `>`).
        for cursor in ("▸", ">", "> "):
            focused_tray = (
                "────────────────────────────────────────\n"
                ">\n"
                "────────────────────────────────────────\n"
                f"  {cursor} ● Agent(research: Reviewer) · Running · 12s\n"
                "────────────────────────────────────────\n"
                "? for shortcuts         auto · Gemini 4\n"
            )
            self.assertTrue(desk.busy_on_screen("agy", focused_tray), msg=cursor)

        # Parenthesized footer count `(1 subagent(s))` also matches.
        paren_footer = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon (1 subagent(s))\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", paren_footer))

        # Active subagent/swarm previews ending in ordinary words `done`/`failed` stay busy;
        # background shell commands alone stay idle unless commands=True.
        for active_row in (
            "  ● Swarm(CI Triage) · #4 bob: why build failed",
            "  ● Agent(self: Debugger) · Checking why test failed",
        ):
            screen = (
                "────────────────────────────────────────\n"
                ">\n"
                "────────────────────────────────────────\n"
                f"{active_row}\n"
                "────────────────────────────────────────\n"
                "? for shortcuts              auto · Gemini 4 Neon · xhigh\n"
            )
            self.assertTrue(desk.busy_on_screen("agy", screen), msg=active_row)
        for bg_row in (
            "  ● [21:44:44] rg failed",
            "  ● [21:44:44] ./run.sh && echo done",
        ):
            screen = (
                "────────────────────────────────────────\n"
                ">\n"
                "────────────────────────────────────────\n"
                f"{bg_row}\n"
                "────────────────────────────────────────\n"
                "? for shortcuts              auto · Gemini 4 Neon · xhigh\n"
            )
            self.assertFalse(desk.busy_on_screen("agy", screen), msg=bg_row)
            self.assertTrue(desk.busy_on_screen("agy", screen, commands=True), msg=bg_row)

        # Wrapped tray continuation `  > build.log`, prompt `> ● ...` + focused tray, and
        # tall draft containing inner `  >` / `>` must all keep active agent rows busy!
        wrapped_tray_gt = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "  ● Agent(self: Builder) · Running ./build.sh\n"
            "  > build.log\n"
            "────────────────────────────────────────\n"
            "? for shortcuts         auto · Gemini 4\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", wrapped_tray_gt))
        self.assertTrue(desk.busy_on_screen("agy", wrapped_tray_gt.replace("  > build.log", "> build.log")))

        prompt_bullet_and_focused_tray = (
            "────────────────────────────────────────\n"
            "> ● fix the bug\n"
            "────────────────────────────────────────\n"
            "  > ● Agent(self: Auditor) · Running · 12s\n"
            "────────────────────────────────────────\n"
            "? for shortcuts         auto · Gemini 4\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", prompt_bullet_and_focused_tray))

        tall_draft_with_inner_gt = (
            "⣽  Running command... 4s\n"
            "────────────────────────────────────────\n"
            "> line 1\n"
            + "".join(f"  line {n}\n" for n in range(2, 11))
            + "  >\n"
            + ">\n"
            + "  line 13\n"
            + "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · xhigh\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", tall_draft_with_inner_gt))

        # Footer counter alone (when active-items tray is collapsed/hidden).
        footer_subagents_only = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · xhigh · 2 subagent(s)\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", footer_subagents_only))

        footer_tasks_only = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · xhigh · 2 task(s) · /tasks\n"
        )
        self.assertFalse(desk.busy_on_screen("agy", footer_tasks_only))
        self.assertTrue(desk.busy_on_screen("agy", footer_tasks_only, commands=True))

        # Active swarm row in tray.
        active_swarm = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "  ● Swarm(Refactor Auth) · #3 alice: drafting tests · 1 new\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · xhigh\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", active_swarm))

        # Running subagent whose summary mentions "Error:" mid-sentence (single space) stays busy.
        subagent_investigating_error = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "  ● Agent(self: Auditor) · Gemini 4 Neon  Investigating Error: 500 · 1m12s\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · xhigh\n"
        )
        self.assertTrue(desk.busy_on_screen("agy", subagent_investigating_error))

    def test_agy_terminal_tray_rows_zero_counts_and_prose_quotes_stay_idle(self):
        # Finished swarm stays in agy's tray with trailing `Done` until dismissed.
        finished_swarm = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "  ● Swarm(Refactor Auth) · 5 posts · Done\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · xhigh\n"
        )
        self.assertFalse(desk.busy_on_screen("agy", finished_swarm))

        # Errored/cancelled/killed tray items must not spin forever.
        for badge in ("· Error: quota exhausted", "  Error: capacity", "· Failed", "· Cancelled", "· Killed"):
            row = (
                "────────────────────────────────────────\n"
                ">\n"
                "────────────────────────────────────────\n"
                f"  ● Agent(self: Auditor) {badge}\n"
                "────────────────────────────────────────\n"
                "? for shortcuts              auto · Gemini 4 Neon · xhigh\n"
            )
            self.assertFalse(desk.busy_on_screen("agy", row), msg=badge)

        # Terminal tray rows mentioning counts or `esc to cancel` must NOT fall through as busy.
        for terminal_row in (
            "  ● Agent(self: Auditor) · Error: 1 subagent(s) timed out",
            "  ● Swarm(Fix 1 subagent(s)) · 5 posts · Done",
            '  ● [21:44:44] rg "(esc to cancel" · Done',
        ):
            row = (
                "────────────────────────────────────────\n"
                ">\n"
                "────────────────────────────────────────\n"
                f"{terminal_row}\n"
                "────────────────────────────────────────\n"
                "? for shortcuts              auto · Gemini 4 Neon · xhigh\n"
            )
            self.assertFalse(desk.busy_on_screen("agy", row), msg=terminal_row)

        # Zero counts on the footer never count as active work.
        zero_counts = (
            "────────────────────────────────────────\n"
            ">\n"
            "────────────────────────────────────────\n"
            "? for shortcuts    auto · Gemini 4 Neon · 0 subagent(s) · 0 task(s)\n"
        )
        self.assertFalse(desk.busy_on_screen("agy", zero_counts))

        # Chat prose/diffs above the prompt quoting tray rows, counts, or `esc to cancel` stay idle.
        prose_above_prompt = (
            '● Fixed matcher for "esc to cancel", "1 subagent(s)", and "2 task(s) · /tasks".\n'
            "  ● Agent(self: Full Codebase Auditor) · Gemini 4 Neon  Running · 7m5s\n"
            "  ● Swarm(Refactor Auth) · #3 alice: drafting tests\n"
            "  ● [16:30:23] npx astro dev running\n"
            "────────────────────────────────────────\n"
            "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · medium\n"
        )
        self.assertFalse(desk.busy_on_screen("agy", prose_above_prompt))

        # Multi-line unsent user draft inside the prompt box quoting busy strings stays idle.
        draft_inside_prompt = (
            "────────────────────────────────────────\n"
            "> Please investigate why\n"
            "  ● Agent(self: Auditor) · 1 subagent(s)\n"
            "  esc to cancel\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · medium\n"
        )
        self.assertFalse(desk.busy_on_screen("agy", draft_inside_prompt))

        # User pasting a tray row at the start of their prompt stays idle (not a real tray row!).
        pasted_tray_in_prompt = (
            "────────────────────────────────────────\n"
            "> ● Agent(self: Auditor) · Running · 7m5s\n"
            "────────────────────────────────────────\n"
            "? for shortcuts              auto · Gemini 4 Neon · medium\n"
        )
        self.assertFalse(desk.busy_on_screen("agy", pasted_tray_in_prompt))

        # Borderless prose quoting `1 subagent(s)` or `esc to cancel` stays idle.
        borderless_prose = (
            'Updated docs for "esc to cancel" and 1 subagent(s) reporting.\n'
            "All checks green.\n"
        )
        self.assertFalse(desk.busy_on_screen("agy", borderless_prose))

    def test_codex_says_so_in_words(self):
        self.assertTrue(
            desk.busy_on_screen("codex", "• Working (3s • esc to interrupt)\n")
        )
        self.assertFalse(desk.busy_on_screen("codex", "⣽  not its sign\n› Ask Codex\n"))


class Conversations(unittest.TestCase):
    AGENTS: ClassVar[dict] = {
        "aaaa1111-0000": {"name": "ledger-core-7d"},
        "aaaa2222-0000": {"name": "webapp-fb"},
    }
    SAVED: ClassVar[list] = ["aaaa1111-0000", "bbbb3333-0000"]

    def test_a_conversation_is_named_by_its_id_its_start_or_its_session_name(self):
        pick = desk.pick_conversation
        self.assertEqual(
            pick("bbbb3333-0000", self.AGENTS, self.SAVED), "bbbb3333-0000"
        )
        self.assertEqual(pick("bbbb", self.AGENTS, self.SAVED), "bbbb3333-0000")
        self.assertEqual(
            pick("ledger-core-7d", self.AGENTS, self.SAVED), "aaaa1111-0000"
        )

    def test_a_start_shared_by_several_or_by_none_is_refused(self):
        with self.assertRaises(desk.Refused):
            desk.pick_conversation("aaaa", self.AGENTS, self.SAVED)
        with self.assertRaises(desk.Refused):
            desk.pick_conversation("zzzz", self.AGENTS, self.SAVED)

    def test_a_folder_is_filed_the_way_claude_code_files_it(self):
        self.assertEqual(
            desk.stored_as("/home/dev/ledger-core/.claude/worktrees/ui-redesign"),
            "-home-dev-ledger-core--claude-worktrees-ui-redesign",
        )

    def test_only_a_running_process_counts_as_alive(self):
        self.assertFalse(desk.is_alive(None))
        self.assertFalse(desk.is_alive({"name": "x"}))
        self.assertTrue(desk.is_alive({"pid": os.getpid()}))


class Unlisted(unittest.TestCase):
    PROJECTS: ClassVar[dict] = {
        "acme": "/home/k/ledger-core",
        "webapp": "/var/www/webapp",
        "webapp-docs": "/var/www/webapp/docs",
    }

    def test_a_folder_belongs_to_the_deepest_project_that_holds_it(self):
        project_of = desk.project_of
        self.assertEqual(
            project_of("/home/k/ledger-core/.claude/worktrees/x", self.PROJECTS),
            "acme",
        )
        self.assertEqual(
            project_of("/var/www/webapp/docs/pages", self.PROJECTS), "webapp-docs"
        )
        self.assertEqual(project_of("/var/www/webapp", self.PROJECTS), "webapp")
        self.assertEqual(project_of("/home/k/ledger-core-old", self.PROJECTS), "other")

    def test_a_demo_desk_can_keep_to_sessions_under_one_folder(self):
        alive = os.getpid()
        agents = {
            "demo": {"kind": "interactive", "pid": alive, "cwd": "/tmp/demo/repo"},
            "his": {"kind": "interactive", "pid": alive, "cwd": "/home/k/ledger-core"},
        }
        with (
            mock.patch.dict(os.environ, {"DESK_TABS_UNDER": "/tmp/demo"}),
            mock.patch.object(desk, "panes_by_tty", dict),
        ):
            rows = desk.unlisted({}, agents, {})
        self.assertEqual([row["id"] for row in rows], ["demo"])

    def test_live_interactive_sessions_outside_desk_are_listed_once(self):
        alive = os.getpid()
        registry = {"acme/a": {"history": [desk.segment("claude", "in-desk")]}}
        agents = {
            "in-desk": {
                "kind": "interactive",
                "pid": alive,
                "cwd": "/home/k/ledger-core",
            },
            "loose-one": {
                "kind": "interactive",
                "pid": alive,
                "cwd": "/var/www/webapp",
                "name": "release",
                "status": "busy",
            },
            "asking": {
                "kind": "interactive",
                "pid": alive,
                "cwd": "/opt/scratch",
                "status": "idle",
                "waitingFor": "permission",
            },
            "ephemeral-bare-tmp": {
                "kind": "interactive",
                "pid": alive,
                "cwd": "/tmp",
                "name": "tmp-0b",
                "status": "idle",
            },
            "ephemeral-scratch": {
                "kind": "interactive",
                "pid": alive,
                "cwd": "/tmp/claude-1000/scratchpad-subagent",
                "status": "busy",
            },
            "background": {"kind": "background", "pid": alive, "cwd": "/tmp"},
            "gone": {"kind": "interactive", "pid": 0, "cwd": "/tmp"},
        }
        rows = desk.unlisted(registry, agents, self.PROJECTS)
        self.assertEqual(
            [(row["id"], row["project"], row["name"], row["state"]) for row in rows],
            [
                ("asking", "other", "asking", "needs you: permission"),
                ("loose-one", "webapp", "release", "busy"),
            ],
        )
        self.assertFalse(any(row["in_desk"] for row in rows))
        self.assertTrue(all(row["transcript"] is None for row in rows))


class Answering(unittest.TestCase):
    def test_one_single_choice_question_is_its_number_alone(self):
        self.assertEqual(
            desk.answer_keys([{"options": 2, "picks": [2]}]), [("key", "2")]
        )

    def test_own_words_are_the_type_something_number_then_the_words(self):
        self.assertEqual(
            desk.answer_keys([{"options": 2, "picks": [], "text": "Medium"}]),
            [("key", "3"), ("text", "Medium"), ("key", "Enter")],
        )

    def test_several_questions_or_tick_boxes_end_on_the_review_screen(self):
        plan = [
            {"options": 2, "picks": [2]},
            {"options": 3, "multi": True, "picks": [1, 3]},
        ]
        self.assertEqual(
            desk.answer_keys(plan),
            [
                ("key", "2"),
                ("key", "1"),
                ("key", "3"),
                ("key", "Tab"),
                ("review", ""),
                ("key", "1"),
            ],
        )
        self.assertEqual(
            desk.answer_keys([{"options": 3, "multi": True, "picks": [2]}]),
            [("key", "2"), ("key", "Tab"), ("review", ""), ("key", "1")],
        )


class TmuxConfig(unittest.TestCase):
    """tmux/desk.conf loads cleanly on a private tmux server, with the key sheet on h and the terminal popup on t."""

    def test_it_loads_and_binds_the_sheet_and_the_popup(self):
        socket = ["tmux", "-L", f"desk-conf-{os.getpid()}", "-f", "/dev/null"]

        def run(*args):
            return subprocess.run(
                socket + list(args), capture_output=True, text=True, check=False
            )

        self.addCleanup(run, "kill-server")
        run("new-session", "-d", "-s", "t/conf")
        conf = desk.REPO / "tmux" / "desk.conf"

        loaded = run("source-file", str(conf))

        self.assertEqual((loaded.returncode, loaded.stderr), (0, ""))
        self.assertIn("display-popup", run("list-keys", "-T", "prefix", "h").stdout)
        self.assertIn("DESK_KEYS/show", run("list-keys", "-T", "prefix", "h").stdout)
        self.assertIn(
            "#{pane_current_path}", run("list-keys", "-T", "prefix", "t").stdout
        )
        keys = (
            run("show-environment", "-g", "DESK_KEYS").stdout.strip().split("=", 1)[1]
        )
        self.assertTrue(os.access(os.path.join(keys, "show"), os.X_OK))
        self.assertIn(
            "desk rename --prompt", run("list-keys", "-T", "prefix", "$").stdout
        )
        self.assertIn("desk rm --park", run("list-keys", "-T", "prefix", "X").stdout)
        notes = run("list-keys", "-N", "-T", "prefix").stdout
        for key in "swnShat$X":
            self.assertRegex(notes, rf"(?m)^(?:\S+\s+)?{re.escape(key)}\s+\S")
        desk_bin = (
            run("show-environment", "-g", "DESK_BIN").stdout.strip().split("=", 1)[1]
        )
        self.assertTrue(os.access(os.path.join(desk_bin, "desk"), os.X_OK))


class Seen(unittest.TestCase):
    def test_switching_to_a_stream_tells_desk_by_its_stream_id(self):
        with (
            tempfile.TemporaryDirectory() as folder,
            mock.patch.dict(os.environ, {"DESK_HOME": folder, "DESK_URL": "http://127.0.0.1:9"}),
        ):
            desk.write_json(
                desk.registry_file(),
                {"webapp/release-8.3.0": {"id": "webapp/release-8.3.0"}},
            )
            sent = []
            with mock.patch.object(
                desk.urllib.request,
                "urlopen",
                lambda r, timeout: sent.append(r) or io.BytesIO(b""),
            ):
                desk.main(["seen", "webapp/release-8_3_0"])
                desk.main(["seen", "not-a-stream"])
            self.assertEqual(
                [json.loads(r.data) for r in sent], [{"stream": "webapp/release-8.3.0"}]
            )
            self.assertTrue(sent[0].full_url.endswith("/hooks/seen"))

    def test_it_is_quiet_when_desk_is_not_running(self):
        with (
            tempfile.TemporaryDirectory() as folder,
            mock.patch.dict(os.environ, {"DESK_HOME": folder}),
        ):
            desk.write_json(desk.registry_file(), {"t/a": {"id": "t/a"}})
            with mock.patch.object(
                desk.urllib.request, "urlopen", side_effect=ConnectionRefusedError()
            ):
                self.assertEqual(desk.main(["seen", "t/a"]), 0)


class LocalSlot(unittest.TestCase):
    def test_only_one_stream_runs_on_the_local_model(self):
        with (
            tempfile.TemporaryDirectory() as folder,
            mock.patch.dict(os.environ, {"DESK_HOME": folder}),
        ):
            desk.write_json(
                desk.user_config_file(),
                {
                    "harnesses": {
                        "local-llm": {
                            "binary": "claude-local",
                            "claude_like": True,
                            "exclusive_slot": "gpu",
                        }
                    }
                },
            )
            registry = {
                "a/one": {"history": [desk.segment("local-llm")]},
                "a/two": {"history": [desk.segment("claude")]},
                "a/old": {"history": [desk.segment("local-llm")]},
            }
            running = {
                "a/one": {"attached": False, "command": "node"},
                "a/two": {"attached": False, "command": "node"},
            }
            self.assertEqual(desk.local_slot_holder(registry, running), "a/one")
            self.assertIsNone(
                desk.local_slot_holder(registry, {"a/two": running["a/two"]})
            )
            shell_name = Path(os.environ.get("SHELL") or "/bin/sh").name
            exited = {"a/one": {"attached": False, "command": shell_name}}
            self.assertIsNone(desk.local_slot_holder(registry, exited))


class Tabs(unittest.TestCase):
    def test_a_title_becomes_a_name_desk_accepts_cut_at_a_word(self):
        name = desk.stream_name_from(
            "Trove action execution with user approval", "df19a61a-09a0"
        )
        self.assertEqual(name, "trove-action-execution-with-user")
        self.assertEqual(desk.stream_id("acme", name), f"acme/{name}")
        self.assertEqual(
            desk.stream_name_from("Webapp 8.3.0 release plan!", "x"),
            "webapp-8-3-0-release-plan",
        )
        self.assertEqual(
            desk.stream_name_from(None, "df19a61a-09a0"), "session-df19a61a"
        )
        self.assertEqual(
            desk.stream_name_from("???", "df19a61a-09a0"), "session-df19a61a"
        )

    def test_the_title_is_the_last_one_in_the_transcript(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "t.jsonl"
            path.write_text(
                '{"type":"ai-title","aiTitle":"First"}\n'
                '{"type":"assistant","message":{"content":[]}}\n'
                '{"type":"ai-title","aiTitle":"Model \\"cap\\" is slow"}\n'
            )
            self.assertEqual(desk.title_of(str(path)), 'Model "cap" is slow')
            self.assertIsNone(desk.title_of(str(Path(folder) / "missing.jsonl")))
            self.assertIsNone(desk.title_of(None))


class Registry(unittest.TestCase):
    def test_streams_are_found_by_full_or_short_name_and_by_project(self):
        registry = {
            "ee/ui": {"id": "ee/ui", "project": "ee"},
            "ee/perf": {"id": "ee/perf", "project": "ee"},
            "webapp/ui": {"id": "webapp/ui", "project": "webapp"},
        }
        self.assertEqual(desk.lookup(registry, "ee/ui")["id"], "ee/ui")
        self.assertEqual(desk.lookup(registry, "perf")["id"], "ee/perf")
        with self.assertRaises(desk.Refused):
            desk.lookup(registry, "ui")
        with self.assertRaises(desk.Refused):
            desk.lookup(registry, "nothing")
        self.assertEqual(len(desk.targets(registry, "ee")), 2)
        self.assertEqual(len(desk.targets(registry, "all")), 3)
        self.assertEqual(
            [e["id"] for e in desk.targets(registry, "webapp/ui")], ["webapp/ui"]
        )

    def test_streams_are_numbered_in_the_order_they_were_made(self):
        registry = {
            "ee/ui": {"id": "ee/ui", "created": 300},
            "desk/app": {"id": "desk/app", "created": 100},
            "webapp/b": {"id": "webapp/b", "created": 200},
            "webapp/a": {"id": "webapp/a", "created": 200},
            "old/one": {"id": "old/one"},
        }
        self.assertEqual(
            desk.numbers(registry),
            {"old/one": 1, "desk/app": 2, "webapp/a": 3, "webapp/b": 4, "ee/ui": 5},
        )

    def test_the_registry_is_written_whole_and_read_back(self):
        with tempfile.TemporaryDirectory() as folder:
            os.environ["DESK_HOME"] = folder
            try:
                desk.write_json(desk.registry_file(), {"ee/x": {"id": "ee/x"}})
                self.assertEqual(
                    desk.read_json(desk.registry_file()), {"ee/x": {"id": "ee/x"}}
                )
                self.assertEqual(
                    json.loads(Path(folder, "streams.json").read_text())["ee/x"]["id"],
                    "ee/x",
                )
                self.assertEqual(desk.read_json(Path(folder, "missing.json")), {})
            finally:
                del os.environ["DESK_HOME"]


class Next(unittest.TestCase):
    def test_a_stream_that_asks_comes_before_an_idle_one_and_the_current_is_skipped(
        self,
    ):
        marked = [("idle", "ee/ops"), ("", "ee/busy"), ("needs you", "cx/phasing")]
        self.assertEqual(desk.next_stream(marked, "ee/busy"), "cx/phasing")
        self.assertEqual(desk.next_stream(marked, "cx/phasing"), "ee/ops")
        self.assertIsNone(
            desk.next_stream([("", "ee/busy"), ("idle", "ee/ops")], "ee/ops")
        )


@unittest.skipUnless(shutil.which("tmux"), "needs tmux")
class Rename(unittest.TestCase):
    """desk rename: an open stream's session is renamed live with its agent untouched, a parked stream's entry
    moves, and a taken or bad name is refused. Runs a private tmux server (DESK_TMUX_SOCKET)."""

    def setUp(self):
        self.home = tempfile.TemporaryDirectory()
        self.told = []
        patches = [
            mock.patch.dict(
                os.environ,
                {
                    "DESK_TMUX_SOCKET": f"desk-rename-{os.getpid()}",
                    "DESK_HOME": self.home.name,
                    "SHELL": "/bin/bash",
                },
            ),
            mock.patch.object(desk, "agent_command", return_value=FAKE_AGENT_CMD),
            mock.patch.object(
                desk,
                "tell_desk",
                lambda path, body: self.told.append((path, body)) or True,
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        self.addCleanup(self.home.cleanup)
        self.addCleanup(lambda: desk.tmux("kill-server", check=False))

    def entry(self, name, parked=False):
        return {
            "id": f"t/{name}",
            "project": "t",
            "stream": name,
            "dir": self.home.name,
            "history": [desk.segment("claude", f"s-{name}")],
            "parked": parked,
        }

    def rename(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            desk.main(["rename", *args])
        return out.getvalue()

    def test_an_open_stream_is_renamed_live_with_the_same_agent(self):
        entry = self.entry("agent")
        desk.write_json(desk.registry_file(), {"t/agent": entry})
        desk.start(entry, resume=False)
        pane = desk.open_sessions()["t/agent"]["pane"]
        pid = desk.tmux("display-message", "-p", "-t", pane, "#{pane_pid}").stdout

        said = self.rename("t/agent", "ship.v2")

        sessions = desk.open_sessions()
        self.assertNotIn("t/agent", sessions)
        self.assertEqual(sessions["t/ship_v2"]["pane"], pane)
        self.assertEqual(
            desk.tmux("display-message", "-p", "-t", pane, "#{pane_pid}").stdout, pid
        )
        registry = desk.read_json(desk.registry_file())
        self.assertEqual(list(registry), ["t/ship.v2"])
        self.assertEqual(
            (
                registry["t/ship.v2"]["id"],
                registry["t/ship.v2"]["stream"],
                desk.conversation_of(registry["t/ship.v2"]),
            ),
            ("t/ship.v2", "ship.v2", "s-agent"),
        )
        self.assertEqual(
            self.told, [("/hooks/renamed", {"from": "t/agent", "to": "t/ship.v2"})]
        )
        self.assertIn("same agent still running", said)
        self.assertIn(
            "its own label for the conversation until the stream next restarts", said
        )

    def test_a_parked_stream_only_moves_its_entry(self):
        desk.write_json(desk.registry_file(), {"t/old": self.entry("old", parked=True)})

        said = self.rename("old", "new")

        self.assertEqual(desk.open_sessions(), {})
        registry = desk.read_json(desk.registry_file())
        self.assertEqual(list(registry), ["t/new"])
        self.assertTrue(registry["t/new"]["parked"])
        self.assertEqual(said.strip(), "t/old is now t/new.")
        self.assertEqual(
            self.told, [("/hooks/renamed", {"from": "t/old", "to": "t/new"})]
        )

    def test_a_taken_bad_or_other_project_name_is_refused(self):
        registry = {
            "t/a": self.entry("a", parked=True),
            "t/b": self.entry("b", parked=True),
        }
        desk.write_json(desk.registry_file(), registry)
        for name in ("b", "Has Space", "other/a", "a"):
            with self.subTest(name=name), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(desk.main(["rename", "t/a", name]), 1)
        self.assertEqual(desk.read_json(desk.registry_file()), registry)
        self.assertEqual(self.told, [])

    def test_desk_not_answering_is_said(self):
        desk.write_json(desk.registry_file(), {"t/old": self.entry("old", parked=True)})
        with mock.patch.object(desk, "tell_desk", return_value=False):
            said = self.rename("old", "new")
        self.assertIn("keep the old name", said)


if __name__ == "__main__":
    unittest.main()


# An agent stand-in: shows a question dialog, takes one key, then echoes whatever it is sent.
# Uses Python rather than `sh -c` because macOS `/bin/sh` reports process name `bash`, matching `$SHELL`.
FAKE_AGENT_PY = (
    "import os, sys, termios, tty; "
    "sys.stdout.write('Which size?\\n1. Small\\n2. Large\\nEnter to select\\n'); "
    "sys.stdout.flush(); "
    "fd = sys.stdin.fileno(); old = termios.tcgetattr(fd); "
    "tty.setcbreak(fd); c = sys.stdin.read(1); "
    "termios.tcsetattr(fd, termios.TCSADRAIN, old); "
    "sys.stdout.write('\\033[2J\\033[Hpicked ' + c + '\\n'); sys.stdout.flush(); "
    "os.execvp('cat', ['cat'])"
)
FAKE_AGENT_CMD = [sys.executable, "-c", FAKE_AGENT_PY]


class History(unittest.TestCase):
    """A stream's segments: Codex and agy pick their own conversation ids, which desk finds afterwards in their
    records, and a later restore resumes that conversation by id."""

    def setUp(self):
        self.home = tempfile.TemporaryDirectory()
        self.addCleanup(self.home.cleanup)
        root = Path(self.home.name)
        self.folder = root / "repo"
        self.folder.mkdir()
        patch = mock.patch.dict(
            os.environ,
            {
                "DESK_HOME": str(root / "desk"),
                "CODEX_HOME": str(root / "codex"),
                "DESK_AGY_HOME": str(root / "agy"),
            },
        )
        patch.start()
        self.addCleanup(patch.stop)

    def rollout(self, conversation, folder, forked=False):
        day = Path(os.environ["CODEX_HOME"]) / "sessions" / "2026" / "11" / "28"
        day.mkdir(parents=True, exist_ok=True)
        meta = {
            "id": conversation,
            "cwd": str(folder),
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()),
        }
        if forked:
            meta["forked_from_id"] = "parent"
        (day / f"rollout-2026-11-28T04-29-37-{conversation}.jsonl").write_text(
            json.dumps({"type": "session_meta", "payload": meta}) + "\n"
        )

    def entry(self, agent, conversation=None):
        return {
            "id": "t/a",
            "project": "t",
            "stream": "a",
            "dir": str(self.folder),
            "parked": True,
            "history": [desk.segment(agent, conversation)],
        }

    def test_a_codex_segment_finds_its_own_conversation(self):
        entry = self.entry("codex")
        other = {
            "id": "t/b",
            "dir": str(self.folder),
            "history": [desk.segment("codex", "taken")],
        }
        registry = {"t/a": entry, "t/b": other}
        self.rollout("elsewhere", "/somewhere/else")
        self.rollout("taken", self.folder)
        self.rollout("sub-agent", self.folder, forked=True)
        self.rollout("mine", self.folder)
        desk.write_json(desk.registry_file(), registry)

        self.assertEqual(desk.remember_conversation(registry, entry), "mine")
        self.assertEqual(
            desk.conversation_of(desk.read_json(desk.registry_file())["t/a"]), "mine"
        )

    def test_an_agy_segment_finds_the_conversation_it_started(self):
        brain = Path(os.environ["DESK_AGY_HOME"]) / "brain"
        (brain / "claimed").mkdir(parents=True)
        (brain / "new-one").mkdir()
        entry = self.entry("agy")
        registry = {"t/a": entry, "t/b": {"history": [desk.segment("agy", "claimed")]}}

        self.assertEqual(desk.find_conversation(entry, registry), "new-one")
        entry["history"][-1]["started"] = int(time.time()) + 60
        self.assertIsNone(desk.find_conversation(entry, registry))

    def test_restore_resumes_codex_by_its_id(self):
        entry = self.entry("codex", "c-123")
        desk.write_json(desk.registry_file(), {"t/a": entry})
        with (
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "start") as start,
            contextlib.redirect_stdout(io.StringIO()),
        ):
            desk.main(["restore", "t/a"])
        self.assertEqual(start.call_args.kwargs["resume"], True)
        self.assertEqual(desk.conversation_of(start.call_args.args[0]), "c-123")


FIXTURES = Path(__file__).parent / "fixtures"


def since(stamp, ended=None, agent="claude", conversation="c"):
    seg = desk.segment(agent, conversation)
    seg["started"], seg["ended"] = desk.epoch(stamp), ended and desk.epoch(ended)
    return seg


class Records(unittest.TestCase):
    """Each harness's own record, read for one segment: user's words, the agent's, commands, files, a question."""

    def found(self, read, name, seg):
        found = {
            "title": None,
            "said": [],
            "commands": [],
            "files": [],
            "question": None,
            "record": None,
        }
        read(FIXTURES / name, seg, found)
        return found

    def test_claude(self):
        found = self.found(
            desk.read_claude, "claude-session.jsonl", since("2026-11-28T01:59:00")
        )
        self.assertEqual(
            [(who, text) for _at, who, text in found["said"]],
            [
                ("user", "Create notes.txt with alpha, and keep it short."),
                ("agent", "I will write notes.txt."),
                ("agent", "notes.txt is written. One question before I commit."),
            ],
        )
        self.assertEqual(found["commands"], ["git status --short"])
        self.assertEqual(found["files"], ["/work/repo/notes.txt"])
        self.assertEqual(found["question"][0]["question"], "Commit notes.txt now?")
        self.assertEqual(found["title"], "Notes file for the probe")

    def test_codex(self):
        found = self.found(
            desk.read_codex, "codex-rollout.jsonl", since("2026-11-28T02:09:00")
        )
        self.assertEqual(
            [(who, text) for _at, who, text in found["said"]],
            [
                ("user", "Read the handoff, then add beta to notes.txt."),
                ("agent", "I'll read the handoff first."),
                ("agent", "beta is added and src/app.py now sets x to 2."),
            ],
        )
        self.assertEqual(
            found["commands"], ["printf 'beta\\n' >> notes.txt\ngit status"]
        )
        self.assertEqual(found["files"], ["src/app.py"])

    def test_agy(self):
        found = self.found(
            desk.read_agy, "agy-transcript.jsonl", since("2026-11-28T02:19:00")
        )
        self.assertEqual(
            [(who, text) for _at, who, text in found["said"]],
            [
                ("user", "Append gamma to notes.txt, then run git status."),
                ("agent", "gamma is appended and docs/plan.md is written."),
            ],
        )
        self.assertEqual(found["commands"], ["echo gamma >> notes.txt && git status"])
        self.assertEqual(found["files"], ["/work/repo/docs/plan.md"])

    def test_only_the_segment_s_own_stretch_is_read(self):
        found = self.found(
            desk.read_claude,
            "claude-session.jsonl",
            since("2026-11-28T00:00:00", "2026-11-28T01:30:00"),
        )
        self.assertEqual(
            [text for _at, _who, text in found["said"]],
            ["An older request, before this stretch"],
        )


class Handoff(unittest.TestCase):
    """The handoff file: what the new harness has not seen, from each record, with Desk's summary or the reason
    there is none."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        env = {
            "HOME": str(root),
            "DESK_HOME": str(root / "desk"),
            "CODEX_HOME": str(root / "codex"),
            "DESK_AGY_HOME": str(root / "agy"),
        }
        patch = mock.patch.dict(os.environ, env)
        patch.start()
        self.addCleanup(patch.stop)
        claude = root / ".claude" / "projects" / "-work-repo"
        claude.mkdir(parents=True)
        shutil.copy(FIXTURES / "claude-session.jsonl", claude / "cl-1.jsonl")
        day = root / "codex" / "sessions" / "2026" / "11" / "28"
        day.mkdir(parents=True)
        shutil.copy(
            FIXTURES / "codex-rollout.jsonl",
            day / "rollout-2026-11-28T04-10-00-cx-1.jsonl",
        )
        logs = root / "agy" / "brain" / "ag-1" / ".system_generated" / "logs"
        logs.mkdir(parents=True)
        shutil.copy(FIXTURES / "agy-transcript.jsonl", logs / "transcript_full.jsonl")
        db = sqlite3.connect(root / "agy" / "conversation_summaries.db")
        db.execute(
            "create table conversation_summaries (conversation_id text, title text)"
        )
        db.execute("insert into conversation_summaries values ('ag-1', 'Append Gamma')")
        db.commit()
        db.close()
        self.repo = root / "repo"
        (self.repo / ".planning" / "p").mkdir(parents=True)
        (self.repo / ".planning" / "p" / "task_plan.md").write_text(
            "# Plan\n\n## Next Step\nAdd delta.\n"
        )
        subprocess.run(
            ["git", "init", "-q", str(self.repo)], capture_output=True, check=True
        )
        (self.repo / "notes.txt").write_text("alpha\nbeta\n")
        subprocess.run(
            ["git", "-C", str(self.repo), "add", "notes.txt"],
            capture_output=True,
            check=True,
        )
        subprocess.run(
            [
                "git",
                "-C",
                str(self.repo),
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "Add notes",
            ],
            capture_output=True,
            check=True,
        )
        (self.repo / "notes.txt").write_text("alpha\nbeta\ngamma\n")
        self.entry = {
            "id": "t/a",
            "project": "t",
            "stream": "a",
            "dir": str(self.repo),
            "history": [
                since("2026-11-28T01:59:00", "2026-11-28T02:05:00", "claude", "cl-1"),
                since("2026-11-28T02:09:00", "2026-11-28T02:15:00", "codex", "cx-1"),
                since("2026-11-28T02:19:00", None, "agy", "ag-1"),
            ],
        }

    def test_a_harness_sees_what_happened_since_it_left_or_everything(self):
        agents = lambda to: [
            seg["agent"] for seg in desk.handoff_segments(self.entry, to)
        ]
        self.assertEqual(agents("claude"), ["codex", "agy"])
        self.assertEqual(agents("codex"), ["agy"])
        self.entry["history"] = self.entry["history"][:1]
        self.assertEqual(agents("agy"), ["claude"])

    def test_empty_aborted_target_segments_do_not_hide_earlier_handoff_history(self):
        entry = {
            "id": "t/m",
            "dir": str(self.repo),
            "history": [
                {"agent": "opencode", "conversation": "ses_1", "started": 100, "ended": 200},
                {"agent": "agy", "conversation": None, "started": 200, "ended": 210},
                {"agent": "opencode", "conversation": None, "started": 210, "ended": None},
            ],
        }
        self.assertEqual(
            [seg["agent"] for seg in desk.handoff_segments(entry, "agy")],
            ["opencode", "agy", "opencode"],
        )

    def test_opencode_v2_session_discovery_and_handoff_digest(self):
        db = Path(self.tmp.name) / "opencode.db"
        conn = sqlite3.connect(db)
        conn.executescript(
            """
            CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                directory TEXT,
                title TEXT,
                time_created INTEGER,
                time_updated INTEGER
            );
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                type TEXT,
                seq INTEGER,
                time_created INTEGER,
                data TEXT
            );
            CREATE TABLE session_part (
                message_id TEXT,
                session_id TEXT,
                ordinal INTEGER,
                type TEXT,
                time_created INTEGER,
                data TEXT
            );
            """
        )
        folder = os.path.realpath(str(self.repo))
        conn.execute(
            "INSERT INTO session_v2 VALUES (?, NULL, ?, ?, ?, ?)",
            ("ses_main", folder, "Setup desktop app", 1_700_000_010_000, 1_700_000_090_000),
        )
        conn.execute(
            "INSERT INTO session_v2 VALUES (?, ?, ?, ?, ?, ?)",
            ("ses_sub", "ses_main", folder, "Subagent", 1_700_000_020_000, 1_700_000_095_000),
        )
        conn.execute(
            "INSERT INTO session_message VALUES (?, ?, 'user', 1, ?, ?)",
            ("m1", "ses_main", 1_700_000_015_000, json.dumps({"text": "Set up the desktop app"})),
        )
        conn.execute(
            "INSERT INTO session_message VALUES (?, ?, 'assistant', 2, ?, ?)",
            ("m2", "ses_main", 1_700_000_030_000, json.dumps({})),
        )
        conn.execute(
            "INSERT INTO session_part VALUES (?, ?, 0, 'text', ?, ?)",
            ("m2", "ses_main", 1_700_000_031_000, json.dumps({"text": "Configured and verified."})),
        )
        conn.execute(
            "INSERT INTO session_part VALUES (?, ?, 1, 'tool', ?, ?)",
            (
                "m2",
                "ses_main",
                1_700_000_032_000,
                json.dumps({"name": "shell", "state": {"status": "completed", "input": {"command": "pytest -q"}}}),
            ),
        )
        conn.execute(
            "INSERT INTO session_part VALUES (?, ?, 2, 'tool', ?, ?)",
            (
                "m2",
                "ses_main",
                1_700_000_033_000,
                json.dumps({"name": "edit", "state": {"status": "completed", "input": {"path": "/work/app.py"}}}),
            ),
        )
        conn.commit()
        conn.close()

        entry = {
            "id": "t/oc",
            "project": "t",
            "stream": "oc",
            "dir": str(self.repo),
            "history": [
                {"agent": "opencode", "conversation": None, "started": 1_700_000_000, "ended": 1_700_000_100},
                {"agent": "agy", "conversation": None, "started": 1_700_000_100, "ended": 1_700_000_110},
                {"agent": "opencode", "conversation": None, "started": 1_700_000_110, "ended": None},
            ],
        }
        reg = {"t/oc": entry}
        with mock.patch.dict(os.environ, {"DESK_OPENCODE_DB": str(db)}):
            self.assertEqual(
                desk.find_opencode_conversation(entry, entry["history"][0], reg),
                "ses_main",
            )
            entry["history"][0]["conversation"] = "ses_main"
            self.assertTrue(desk.needs_handoff(entry, "agy", None))
            found = desk.happened(entry["history"][0])
            self.assertEqual(found["title"], "Setup desktop app")
            self.assertEqual([w for _, w, _ in found["said"]], ["user", "agent"])
            self.assertEqual(found["commands"], ["pytest -q"])
            self.assertEqual(found["files"], ["/work/app.py"])

    def test_the_file_holds_the_note_summary_desk_items_digest_and_transcripts(self):
        reply = {
            "summary": "Where things stand: notes has three lines.",
            "error": None,
            "desk": "- User is to do: Give a login",
        }
        with mock.patch.object(desk, "ask_desk", return_value=reply) as asked:
            path = desk.write_handoff(self.entry, "claude", "Mind the rounding")
        text = path.read_text()

        self.assertEqual(
            path.parent, Path(os.environ["DESK_HOME"]) / "handoffs" / "t" / "a"
        )
        self.assertRegex(path.name, r"^\d{8}-\d{6}-agy-to-claude-[a-f0-9]{32}\.md$")
        for expected in [
            "## User's note\n\nMind the rounding",
            "Where things stand: notes has three lines.",
            "- User is to do: Give a login",
            "Read the handoff, then add beta to notes.txt.",
            "Append gamma to notes.txt, then run git status.",
            "gamma is appended and docs/plan.md is written.",
            "- src/app.py",
            "- /work/repo/docs/plan.md",
            "- `echo gamma >> notes.txt && git status`",
            "Title: Append Gamma",
            "Branch: ",
            " M notes.txt",
            "Add notes",
            "Next step in ",
            "Add delta.",
            "rollout-2026-11-28T04-10-00-cx-1.jsonl",
            "transcript_full.jsonl",
        ]:
            self.assertIn(expected, text)
        self.assertNotIn(
            "Create notes.txt with alpha",
            text,
            "Claude's own stretch is not handed back to it",
        )
        self.assertEqual(asked.call_args.args[0], "/hooks/handoff")
        self.assertIn("Append gamma", asked.call_args.args[1]["digest"])

    def test_desk_s_own_first_prompt_is_not_listed_as_user_s(self):
        seg = since("2026-11-28T02:09:00", None, "codex", "cx-1")
        prompt = desk.FIRST_PROMPT.format(stream="t/a", source="claude", path="/h.md")
        found = {
            "title": None,
            "said": [
                ("2026-11-28T02:10:00Z", "user", prompt),
                ("2026-11-28T02:11:00Z", "user", "Also bump the version."),
            ],
            "commands": [],
            "files": [],
            "question": None,
            "record": None,
        }
        text = desk.digest(self.entry, [(seg, found)])
        self.assertIn("Also bump the version.", text)
        self.assertNotIn("You are taking over", text)

    def test_commands_that_stopped_with_the_switch_are_listed_for_the_next_agent(self):
        with mock.patch.object(desk, "ask_desk", return_value=None):
            text = desk.write_handoff(
                self.entry, "claude", None, ["npx astro dev --port 4321"]
            ).read_text()
        self.assertIn("## Stopped with the switch", text)
        self.assertIn("running in agy's background and ended with it", text)
        self.assertIn("- `npx astro dev --port 4321`", text)
        with mock.patch.object(desk, "ask_desk", return_value=None):
            plain = desk.write_handoff(self.entry, "claude", None).read_text()
        self.assertNotIn("Stopped with the switch", plain)

    def test_without_desk_or_a_summary_the_file_says_so_and_is_still_written(self):
        with mock.patch.object(desk, "ask_desk", return_value=None):
            down = desk.write_handoff(self.entry, "codex", None).read_text()
        self.assertIn(
            "No summary: Desk could not be reached. The digest below is complete.", down
        )
        self.assertIn(
            "its directives, errands and questions for this stream are not listed", down
        )
        self.assertIn("Append gamma to notes.txt", down)

        failed = {
            "summary": None,
            "error": "DeepSeek did not answer within 90 seconds",
            "desk": "Nothing.",
        }
        with mock.patch.object(desk, "ask_desk", return_value=failed):
            text = desk.write_handoff(self.entry, "codex", None).read_text()
        self.assertIn(
            "No summary: DeepSeek did not answer within 90 seconds. The digest below is complete.",
            text,
        )


class Switch(unittest.TestCase):
    """desk switch, with tmux and the agents stood in for: the history, the handoff, park and start."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        patch = mock.patch.dict(os.environ, {"DESK_HOME": self.tmp.name})
        patch.start()
        self.addCleanup(patch.stop)
        self.calls = []
        self.state = "idle"
        self.screen = ""
        self.stopped = None
        self.handoff = Path(self.tmp.name) / "handoff.md"
        stubs = {
            "open_sessions": lambda: {
                "t_a": {
                    "pane": "%7",
                    "attached": False,
                    "command": "node",
                    "screen": self.screen,
                }
            },
            "state_of": lambda entry, sessions, agents: (self.state, ""),
            "claude_agents": dict,
            "needs_handoff": lambda entry, to, note: True,
            "write_handoff": lambda entry, to, note, stopped=None: (
                setattr(self, "stopped", stopped) or self.handoff
            ),
            "start": lambda entry, resume, extra=None, prompt=None: self.calls.append(
                ("start", desk.harness_of(entry), resume, prompt, extra)
            ),
            "tmux": lambda *args, check=True: (
                self.calls.append(("tmux", *args)) or mock.Mock(stdout="")
            ),
            "remember_conversation": lambda registry, entry, wait=0: (
                desk.conversation_of(entry) or "found-id"
            ),
            "has_conversation": lambda conversation: True,
        }
        for name, stub in stubs.items():
            patcher = mock.patch.object(desk, name, stub)
            patcher.start()
            self.addCleanup(patcher.stop)
        mock.patch.object(desk.time, "sleep", lambda seconds: None).start()
        self.addCleanup(mock.patch.stopall)

    def registry(self, *segments, parked=False):
        entry = {
            "id": "t_a",
            "project": "t",
            "stream": "a",
            "dir": self.tmp.name,
            "parked": parked,
            "history": [
                desk.segment(agent, conversation) for agent, conversation in segments
            ],
        }
        desk.write_json(desk.registry_file(), {"t_a": entry})

    def switch(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = desk.main(["switch", "t_a", *args])
        return code, out.getvalue()

    def test_claude_to_codex_starts_codex_on_the_handoff(self):
        self.registry(("claude", "cl-1"))
        code, said = self.switch("--to", "codex", "--note", "Mind the rounding")

        self.assertEqual(code, 0)
        history = desk.read_json(desk.registry_file())["t_a"]["history"]
        self.assertEqual([seg["agent"] for seg in history], ["claude", "codex"])
        self.assertIsNotNone(history[0]["ended"])
        self.assertEqual(history[1]["handoff"], str(self.handoff))
        self.assertNotIn(("tmux", "kill-session", "-t", "=t_a"), self.calls)
        start = next(call for call in self.calls if call[0] == "start")
        self.assertEqual(start[1:3], ("codex", False))
        self.assertIn(f"Read the handoff file {self.handoff} first", start[3])
        self.assertIn("Carry on from the next steps", start[3])
        self.assertNotIn("'", start[3])
        self.assertIsNone(start[4])
        self.assertNotIn("reading", history[1])
        self.assertIn("in a new conversation", said)
        self.assertIn("no Claude hooks", said)

    def test_agy_to_plain_opencode_starts_opencode_on_the_handoff(self):
        self.registry(("agy", "ag-1"))
        code, _said = self.switch("--to", "opencode")

        self.assertEqual(code, 0)
        history = desk.read_json(desk.registry_file())["t_a"]["history"]
        self.assertEqual([seg["agent"] for seg in history], ["agy", "opencode"])
        start = next(call for call in self.calls if call[0] == "start")
        self.assertEqual(start[1:3], ("opencode", False))
        self.assertIn(f"Read the handoff file {self.handoff} first", start[3])

    def test_a_parked_stream_only_reads_in_the_new_harness_and_waits(self):
        self.registry(("claude", "cl-1"), parked=True)
        code, said = self.switch("--to", "agy")

        self.assertEqual(code, 0)
        history = desk.read_json(desk.registry_file())["t_a"]["history"]
        self.assertTrue(history[1]["reading"])
        start = next(call for call in self.calls if call[0] == "start")
        self.assertEqual(start[4], ["--mode", "plan"])
        self.assertIn(f"Read the handoff file {self.handoff} first", start[3])
        self.assertIn("do not carry on with the work yet", start[3])
        self.assertIn("Change nothing", start[3])
        self.assertNotIn("'", start[3])
        self.assertTrue(start[3].startswith(desk.FIRST_PROMPT[:30]))
        self.assertIn("desk parks it again once it has replied", said)

    def test_either_way_can_be_chosen_over_the_default(self):
        self.registry(("claude", "cl-1"), parked=True)
        self.switch("--to", "agy", "--carry-on")
        history = desk.read_json(desk.registry_file())["t_a"]["history"]
        self.assertNotIn("reading", history[-1])
        self.assertIsNone(self.calls[-1][4])

        self.registry(("claude", "cl-1"))
        self.switch("--to", "codex", "--wait")
        history = desk.read_json(desk.registry_file())["t_a"]["history"]
        self.assertTrue(history[-1]["reading"])
        self.assertEqual(self.calls[-1][4], desk.READ_ONLY["codex"])
        with self.assertRaises(SystemExit):
            self.switch("--to", "agy", "--wait", "--carry-on")

    def test_back_to_claude_resumes_its_own_conversation(self):
        self.registry(("claude", "cl-1"), ("codex", "cx-1"))
        code, said = self.switch("--to", "claude")

        self.assertEqual(code, 0)
        history = desk.read_json(desk.registry_file())["t_a"]["history"]
        self.assertEqual(
            [(seg["agent"], seg["conversation"]) for seg in history],
            [("claude", "cl-1"), ("codex", "cx-1"), ("claude", "cl-1")],
        )
        start = next(call for call in self.calls if call[0] == "start")
        self.assertEqual(start[1:3], ("claude", True))
        self.assertIn("back in its own claude conversation", said)
        self.assertNotIn("no Claude hooks", said)

    def test_a_busy_agent_is_refused_unless_now_interrupts_it(self):
        self.registry(("claude", "cl-1"))
        self.state = "busy"
        code, said = self.switch("--to", "agy")
        self.assertEqual(code, 1)
        self.assertIn("add --now to interrupt it", said)
        self.assertEqual(self.calls, [])

        code, _said = self.switch("--to", "agy", "--now")
        self.assertEqual(code, 0)
        self.assertEqual(self.calls[0], ("tmux", "send-keys", "-t", "%7", "Escape"))

    def test_commands_agy_left_in_the_background_do_not_hold_a_switch_back(self):
        self.registry(("agy", "ag-1"))
        self.state = "busy"
        self.screen = WorkingOnScreen.AGY_COMMANDS_ONLY
        code, said = self.switch("--to", "opencode")

        self.assertEqual(code, 0, said)
        self.assertNotIn(("tmux", "send-keys", "-t", "%7", "Escape"), self.calls)
        self.assertNotIn(("tmux", "kill-session", "-t", "=t_a"), self.calls)
        self.assertEqual(
            self.stopped,
            [
                "python3 -m http.server 8742 --bind 127.0.0.1",
                "cd /site && npx astro dev --port 4321",
            ],
        )
        self.assertIn("Stopped 2 command(s) agy was running in the background", said)

    def test_agy_waiting_on_a_subagent_still_needs_now(self):
        self.registry(("agy", "ag-1"))
        self.state = "busy"
        self.screen = WorkingOnScreen.AGY_COMMANDS_ONLY.replace("2 task(s)", "1 subagent(s)")
        code, said = self.switch("--to", "opencode")
        self.assertEqual(code, 1)
        self.assertIn("add --now to interrupt it", said)
        self.assertEqual(self.calls, [])

    def test_the_same_harness_or_one_that_cannot_switch_is_refused(self):
        self.registry(("codex", "cx-1"))
        self.assertEqual(self.switch("--to", "codex")[0], 1)
        # A custom harness with no claude_like/opencode_like/... flag has no way to resume a handoff.
        desk.write_json(desk.user_config_file(), {"harnesses": {"plain": {"binary": "plain"}}})
        self.registry(("plain", None))
        code, said = self.switch("--to", "claude")
        self.assertEqual(code, 1)
        self.assertIn("streams switch between claude, codex, agy, opencode", said)

    def test_empty_stream_switches_directly_without_writing_handoff(self):
        self.registry(("claude", "cl-empty"))
        handoff_called = []
        with (
            mock.patch.object(desk, "needs_handoff", Switch.real_needs_handoff),
            mock.patch.object(desk, "record_of", lambda _seg: None),
            mock.patch.object(
                desk,
                "write_handoff",
                lambda *a: handoff_called.append(a) or self.handoff,
            ),
        ):
            code, said = self.switch("--to", "codex")

        self.assertEqual(code, 0)
        self.assertEqual(handoff_called, [])
        history = desk.read_json(desk.registry_file())["t_a"]["history"]
        self.assertEqual([seg["agent"] for seg in history], ["claude", "codex"])
        self.assertIsNone(history[1]["handoff"])
        self.assertNotIn("reading", history[1])
        start = next(call for call in self.calls if call[0] == "start")
        self.assertEqual(start[1:5], ("codex", False, None, None))
        self.assertIn("switched directly, no handoff needed", said)

        # No handoff means no reason to start a parked agent.
        self.calls.clear()
        self.registry(("claude", "cl-empty"), parked=True)
        with (
            mock.patch.object(desk, "needs_handoff", Switch.real_needs_handoff),
            mock.patch.object(desk, "record_of", lambda _seg: None),
            mock.patch.object(
                desk,
                "write_handoff",
                lambda *a: handoff_called.append(a) or self.handoff,
            ),
        ):
            code, said = self.switch("--to", "agy")
        self.assertEqual(code, 0)
        self.assertEqual(handoff_called, [])
        self.assertFalse(any(call[0] == "start" for call in self.calls))
        self.assertIn("stays parked", said)

        # Adding --note still writes a handoff so the new agent receives the note.
        self.calls.clear()
        self.registry(("claude", "cl-empty"))
        with (
            mock.patch.object(desk, "needs_handoff", Switch.real_needs_handoff),
            mock.patch.object(desk, "record_of", lambda _seg: None),
            mock.patch.object(
                desk,
                "write_handoff",
                lambda *a: handoff_called.append(a) or self.handoff,
            ),
        ):
            code, _said = self.switch("--to", "codex", "--note", "Start with auth.py")
        self.assertEqual(code, 0)
        self.assertEqual(len(handoff_called), 1)

        # Returning from an empty codex segment to claude resumes claude directly with no handoff.
        self.calls.clear()
        handoff_called.clear()
        self.registry(("claude", "cl-1"), ("codex", "cx-empty"))
        with (
            mock.patch.object(desk, "needs_handoff", Switch.real_needs_handoff),
            mock.patch.object(
                desk,
                "happened",
                lambda seg: {
                    "title": None,
                    "said": [(None, "user", "Fix bug")] if seg["agent"] == "claude" else [],
                    "commands": [],
                    "files": [],
                    "question": None,
                    "record": None,
                },
            ),
            mock.patch.object(
                desk,
                "write_handoff",
                lambda *a: handoff_called.append(a) or self.handoff,
            ),
        ):
            code, said = self.switch("--to", "claude")
        self.assertEqual(code, 0)
        self.assertEqual(handoff_called, [])
        start = next(call for call in self.calls if call[0] == "start")
        self.assertEqual(start[1:5], ("claude", True, None, None))
        self.assertIn("back in its own claude conversation", said)


Switch.real_needs_handoff = staticmethod(desk.needs_handoff)


class ParkWhenRead(unittest.TestCase):
    """A paused stream switched to another harness is parked again once the new agent has read and replied."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.open = {"t_a": {"pane": "%7", "attached": False, "command": "agy"}}
        self.state, self.conversation, self.stopped = "idle", "agy-1", []
        self.said = [("2026-12-04T10:00:00Z", "user", desk.READ_PROMPT[:60])]
        stubs = {
            "open_sessions": lambda: dict(self.open),
            "claude_agents": dict,
            "state_of": lambda entry, sessions, agents: (
                ("parked", "") if entry.get("parked") else (self.state, "")
            ),
            "remember_conversation": lambda registry, entry, wait=0: self.conversation,
            "happened": lambda seg: {"said": self.said},
            "stop_agent": lambda entry: (
                self.stopped.append(entry["id"]) or self.open.pop(entry["id"], None)
            ),
            "hand_back": lambda sessions: None,
            "follow_clears": lambda registry, sessions, agents: [],
            "transcript_of": lambda session_id: None,
            "limit_hit": lambda entry, **_kw: None,
        }
        patches = [mock.patch.dict(os.environ, {"DESK_HOME": self.tmp.name})]
        patches += [mock.patch.object(desk, name, stub) for name, stub in stubs.items()]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        seg = desk.segment("agy", "agy-1") | {"reading": True}
        entry = {
            "id": "t_a",
            "project": "t",
            "stream": "a",
            "dir": self.tmp.name,
            "parked": False,
            "history": [desk.segment("claude", "cl-1"), seg],
        }
        desk.write_json(desk.registry_file(), {"t_a": entry})

    def listed(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            desk.main(["ls", "--json"])
        entry = desk.read_json(desk.registry_file())["t_a"]
        return json.loads(out.getvalue())[0]["state"], desk.current(entry)

    def test_once_it_has_replied_and_stopped_it_is_parked_again(self):
        self.said.append(("2026-12-04T10:01:00Z", "agent", "Where it stands: ..."))
        state, seg = self.listed()
        self.assertEqual(state, "parked")
        self.assertEqual(self.stopped, ["t_a"])
        self.assertNotIn("reading", seg)
        self.assertTrue(desk.read_json(desk.registry_file())["t_a"]["parked"])

    def test_it_is_left_alone_while_it_reads_or_before_it_has_said_anything(self):
        self.state = "busy"
        self.said.append(("2026-12-04T10:01:00Z", "agent", "Reading the handoff"))
        self.assertEqual(self.listed()[0], "busy")
        self.state, self.said = "idle", self.said[:1]
        state, seg = self.listed()
        self.assertEqual((state, self.stopped), ("idle", []))
        self.assertTrue(seg["reading"])

    def test_without_its_conversation_id_it_waits_since_a_restore_could_not_reopen_it(
        self,
    ):
        self.conversation = None
        self.said.append(("2026-12-04T10:01:00Z", "agent", "Where it stands: ..."))
        state, seg = self.listed()
        self.assertEqual((state, self.stopped), ("idle", []))
        self.assertTrue(seg["reading"])

    def test_once_he_has_written_to_it_it_is_his_and_stays_open(self):
        self.said += [
            ("2026-12-04T10:01:00Z", "agent", "Where it stands: ..."),
            ("2026-12-04T10:02:00Z", "user", "Go ahead with the next step"),
            ("2026-12-04T10:03:00Z", "agent", "Done."),
        ]
        state, seg = self.listed()
        self.assertEqual((state, self.stopped), ("idle", []))
        self.assertNotIn("reading", seg)

    def test_parking_or_restoring_it_by_hand_ends_the_wait(self):
        with contextlib.redirect_stdout(io.StringIO()):
            desk.main(["park", "t_a"])
        entry = desk.read_json(desk.registry_file())["t_a"]
        self.assertNotIn("reading", desk.current(entry))


class LimitHit(unittest.TestCase):
    """A stream whose last turn stopped because its plan ran out, read from the harness's own record."""

    def record(self, rows):
        path = Path(self.tmp.name) / "record.jsonl"
        path.write_text("".join(json.dumps(r) + "\n" for r in rows))
        return path

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def hit(self, agent, rows):
        entry = {"history": [desk.segment(agent, "x")]}
        with mock.patch.object(desk, "record_of", return_value=self.record(rows)):
            return desk.limit_hit(entry)

    def test_claude_s_rate_limit_error_until_he_types_again(self):
        stopped = {
            "type": "assistant",
            "error": "rate_limit",
            "isApiErrorMessage": True,
            "message": {
                "content": [
                    {
                        "type": "text",
                        "text": "You've hit your session limit · resets 2:40pm",
                    }
                ]
            },
        }
        working = {
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": "Done."}]},
        }
        typed = {"type": "user", "message": {"content": "carry on"}}
        self.assertEqual(
            self.hit("claude", [working, stopped]),
            "You've hit your session limit · resets 2:40pm",
        )
        self.assertIsNone(self.hit("claude", [stopped, typed]))
        self.assertIsNone(self.hit("claude", [stopped, typed, working]))

    def test_codex_s_usage_limit_ends_its_last_turn(self):
        def turn(error=None):
            payload = {"type": "task_complete"} | ({"error": error} if error else {})
            return {"type": "event_msg", "payload": payload}

        limit = {
            "message": "You've hit your usage limit. Try again at 8:03 PM.",
            "codex_error_info": "usage_limit_exceeded",
        }
        self.assertEqual(self.hit("codex", [turn(), turn(limit)]), limit["message"])
        self.assertIsNone(self.hit("codex", [turn(limit), turn()]))
        self.assertIsNone(
            self.hit("codex", [turn({"message": "boom", "codex_error_info": "other"})])
        )

    def test_a_stop_from_long_ago_is_not_news(self):
        old = {
            "type": "assistant",
            "error": "rate_limit",
            "timestamp": "2026-10-29T11:34:14.278Z",
            "message": {
                "content": [{"type": "text", "text": "You've hit your session limit"}]
            },
        }
        self.assertIsNone(self.hit("claude", [old]))
        fresh = old | {
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())
        }
        self.assertEqual(self.hit("claude", [fresh]), "You've hit your session limit")

    def test_another_api_error_falls_back_to_what_the_screen_says(self):
        other = {
            "type": "assistant",
            "error": "unknown",
            "isApiErrorMessage": True,
            "message": {"content": [{"type": "text", "text": "API Error"}]},
        }
        limit = "You've hit your session limit · resets 2:40pm"
        with mock.patch.object(desk, "limit_on_screen", return_value=limit):
            self.assertEqual(self.hit("claude", [other]), limit)
        with mock.patch.object(desk, "limit_on_screen", return_value=None):
            self.assertIsNone(self.hit("claude", [other]))

    def test_the_screen_text_is_read_from_the_agent_s_pane(self):
        screen = (
            "...\n  ⎿  You've hit your session limit · resets 2:40pm (Africa/Cairo)\n❯ "
        )
        with (
            mock.patch.object(
                desk, "open_sessions", return_value={"t_a": {"pane": "%3"}}
            ),
            mock.patch.object(desk, "tmux", return_value=mock.Mock(stdout=screen)),
        ):
            self.assertEqual(
                desk.limit_on_screen({"id": "t_a"}),
                "You've hit your session limit · resets 2:40pm (Africa/Cairo)",
            )

    def test_agy_is_left_to_its_plan_s_usage(self):
        self.assertIsNone(self.hit("agy", [{"type": "USER_INPUT"}]))

    def test_agy_detects_quota_errors_on_screen_without_matching_prose(self):
        entry = {"id": "t_a", "history": [desk.segment("agy", "agy-1")]}
        err_screen = (
            "Working...\n"
            "✗ transport error (ResourceExhausted, HTTP 429): Individual quota reached. "
            "Please upgrade your subscription to increase your limits. Resets in 48h26m51s.\n"
            "────\n> \n"
        )
        self.assertEqual(
            desk.limit_hit(entry, screen=err_screen),
            "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 48h26m51s.",
        )
        self.assertEqual(
            desk.limit_hit(entry, screen="Done\n✗ Quota limit reached · resets in 2h\n> \n"),
            "✗ Quota limit reached · resets in 2h",
        )
        prose_screen = (
            "- Individual quota reached. Please upgrade...\n"
            "> discussing Quota limit reached in docs\n"
            '`grep -E "Usage limit reached|RESOURCE_EXHAUSTED"`\n'
            "All tests pass.\n"
        )
        self.assertIsNone(desk.limit_hit(entry, screen=prose_screen))


@unittest.skipUnless(shutil.which("tmux"), "needs tmux")
class AnyPane(unittest.TestCase):
    """Any Claude in any tmux pane can be steered, found from its process: pid -> tty -> the pane on that tty, in
    any session on the server. A Claude outside tmux can be watched only. Runs a private tmux server."""

    def setUp(self):
        self.home = tempfile.TemporaryDirectory()
        self.addCleanup(self.home.cleanup)
        self.told = []
        patches = [
            mock.patch.dict(
                os.environ,
                {
                    "DESK_TMUX_SOCKET": f"desk-anypane-{os.getpid()}-{id(self)}",
                    "DESK_HOME": self.home.name,
                    "SHELL": "/bin/bash",
                },
            ),
            mock.patch.object(
                desk,
                "tell_desk",
                lambda path, body: self.told.append((path, body)) or True,
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        self.addCleanup(lambda: desk.tmux("kill-server", check=False))
        desk.write_json(desk.registry_file(), {})
        # A Claude someone started in a plain tmux session (Claude Squad, Agent of Empires, by hand...).
        desk.tmux(
            "new-session",
            "-d",
            "-s",
            "squad_work",
            "-x",
            "120",
            "-y",
            "30",
            *FAKE_AGENT_CMD,
        )
        self.pane = desk.tmux(
            "display-message", "-p", "-t", "=squad_work:", "#{pane_id}"
        ).stdout.strip()
        self.pid = int(
            desk.tmux("display-message", "-p", "-t", self.pane, "#{pane_pid}").stdout
        )
        self.until(lambda: "Enter to select" in self.screen())
        self.bare = subprocess.Popen(["sleep", "300"], stdin=subprocess.DEVNULL)
        self.addCleanup(self.bare.kill)
        agents = {
            "0a1b2c3d-squad": {
                "pid": self.pid,
                "kind": "interactive",
                "status": "waiting",
                "name": "squad work",
            },
            "9f8e7d6c-tab": {
                "pid": self.bare.pid,
                "kind": "interactive",
                "status": "idle",
                "name": "a tab",
            },
        }
        patch = mock.patch.object(desk, "claude_agents", lambda: agents)
        patch.start()
        self.addCleanup(patch.stop)

    def screen(self):
        return desk.tmux("capture-pane", "-p", "-t", self.pane, check=False).stdout

    def until(self, ready, seconds=5):
        deadline = time.monotonic() + seconds
        while not ready():
            if time.monotonic() > deadline:
                self.fail(f"timed out; the pane shows:\n{self.screen()}")
            time.sleep(0.1)

    def run_desk(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = desk.main(list(args))
        return code, out.getvalue()

    def test_a_claude_s_pane_is_found_from_its_process(self):
        self.assertEqual(desk.pane_of_pid(self.pid), self.pane)
        self.assertIsNone(desk.pane_of_pid(self.bare.pid))
        self.assertIsNone(desk.pane_of_pid(None))
        self.assertEqual(desk.reach("0a1b2c3d-squad"), ("0a1b2c3d-squad", self.pane))
        self.assertEqual(desk.reach("0a1b2c3d"), ("0a1b2c3d-squad", self.pane))
        self.assertEqual(desk.reach("squad work"), ("0a1b2c3d-squad", self.pane))

    def test_the_pane_is_found_where_a_process_s_open_files_cannot_be_read(self):
        """Desk's own service may not read /proc/<pid>/fd of what he started in his terminal."""

        def refused(path, *args, **kwargs):
            raise PermissionError(13, "Permission denied", path)

        with mock.patch.object(os, "readlink", refused):
            self.assertEqual(desk.pane_of_pid(self.pid), self.pane)

    def test_a_claude_outside_tmux_is_watch_only(self):
        code, said = self.run_desk("send", "9f8e7d6c-tab", "hello")
        self.assertEqual(code, 1)
        self.assertIn(
            "a tab runs outside tmux: Desk can watch it but cannot type into it", said
        )
        self.assertEqual(
            self.run_desk("send", "nobody", "x")[1].strip(),
            "desk: no stream or Claude session 'nobody'",
        )

    def test_answer_capture_and_mark_reach_it(self):
        self.assertIn("Which size?", self.run_desk("capture", "0a1b2c3d-squad")[1])
        plan = json.dumps(
            [
                {
                    "question": "Which size?",
                    "options": 2,
                    "picks": [2],
                    "multi": False,
                    "text": None,
                }
            ]
        )
        code, said = self.run_desk("answer", "0a1b2c3d-squad", plan)
        self.assertEqual((code, said.strip()), (0, "answered 0a1b2c3d-squad"))
        self.until(lambda: "picked 2" in self.screen())

        self.run_desk("mark", "0a1b2c3d-squad=needs you")
        self.assertEqual(
            desk.tmux(
                "show-options", "-v", "-t", "=squad_work:", "@desk"
            ).stdout.strip(),
            "needs you",
        )

    def test_send_types_into_it_and_interrupt_presses_escape_first(self):
        self.run_desk(
            "answer",
            "0a1b2c3d-squad",
            json.dumps(
                [
                    {
                        "question": "Which size?",
                        "options": 2,
                        "picks": [1],
                        "multi": False,
                        "text": None,
                    }
                ]
            ),
        )
        self.until(lambda: "picked 1" in self.screen())
        code, said = self.run_desk("send", "squad work", "carry on")
        self.assertEqual((code, said.strip()), (0, "sent to 0a1b2c3d-squad"))
        self.until(lambda: "carry on" in self.screen())

    def test_switching_to_its_session_tells_desk_its_session_id(self):
        self.run_desk("seen", "squad_work")
        self.assertEqual(self.told, [("/hooks/seen", {"stream": "0a1b2c3d-squad"})])

    def test_ls_says_which_terminal_tabs_can_be_steered(self):
        with (
            mock.patch.object(desk, "is_alive", lambda row: True),
            mock.patch.object(desk, "transcript_of", lambda s: None),
        ):
            rows = {
                row["id"]: row
                for row in json.loads(self.run_desk("ls", "--json", "--all")[1])
            }
        self.assertEqual(rows["0a1b2c3d-squad"]["pane"], self.pane)
        self.assertIsNone(rows["9f8e7d6c-tab"]["pane"])


@unittest.skipUnless(shutil.which("tmux"), "needs tmux")
class Cleared(unittest.TestCase):
    """/clear in a stream's Claude starts a conversation with a new id in the same pane: the stream carries on
    with it, instead of losing its agent to a 'session outside desk' that desk move would stop."""

    def setUp(self):
        self.home = tempfile.TemporaryDirectory()
        self.addCleanup(self.home.cleanup)
        patches = [
            mock.patch.dict(
                os.environ,
                {
                    "DESK_TMUX_SOCKET": f"desk-cleared-{os.getpid()}",
                    "DESK_HOME": self.home.name,
                    "SHELL": "/bin/bash",
                },
            ),
            mock.patch.object(desk, "agent_command", return_value=FAKE_AGENT_CMD),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        self.addCleanup(lambda: desk.tmux("kill-server", check=False))
        self.entry = {
            "id": "shop/work",
            "project": "shop",
            "stream": "work",
            "dir": self.home.name,
            "history": [desk.segment("claude", "old-conv")],
            "parked": False,
        }
        self.entry["history"][0]["started"] = desk.epoch("2026-12-01T10:00:00Z")
        desk.write_json(desk.config_file(), {"shop": self.home.name})
        desk.write_json(desk.registry_file(), {"shop/work": self.entry})
        desk.start(self.entry, resume=False)
        # A loaded box can take seconds to get the wrapper shell to the agent, so the deadline is
        # generous; a dead agent fails fast below instead of spinning the deadline out.
        deadline = time.monotonic() + 30
        # Wait until FAKE_AGENT_CMD actually prints its prompt (not just a transient .bashrc child).
        screen = ""
        while True:
            sess = desk.open_sessions().get("shop/work")
            if sess is not None:
                screen = desk.tmux("capture-pane", "-p", "-t", sess["pane"], check=False).stdout
                if "Which size?" in screen and not desk.agent_exited(sess):
                    break
                if "[desk] the agent exited" in screen:
                    self.fail(f"the agent exited before the prompt: {sess!r}\n{screen}")
            self.assertLess(time.monotonic(), deadline, f"the agent never started: {sess!r}\n{screen}")
            time.sleep(0.05)
        pane = desk.open_sessions()["shop/work"]["pane"]
        pid = int(desk.tmux("display-message", "-p", "-t", pane, "#{pane_pid}").stdout)
        transcript = Path(self.home.name) / "new-conv.jsonl"
        transcript.write_text(
            '{"type":"custom-title"}\n'
            '{"type":"user","timestamp":"2026-12-01T16:55:11.058Z","message":{"content":"/clear"}}\n'
        )
        agents = {
            "new-conv": {"pid": pid, "kind": "interactive", "status": "busy"},
            # Claude in a terminal tab of its own stays outside desk.
            "a-tab": {"pid": os.getpid(), "kind": "interactive", "status": "idle"},
        }
        for patch in [
            mock.patch.object(desk, "claude_agents", lambda: agents),
            mock.patch.object(
                desk,
                "transcript_of",
                lambda s: str(transcript) if s == "new-conv" else None,
            ),
            mock.patch.object(desk, "panes_by_tty", self.panes_with_tab),
        ]:
            patch.start()
            self.addCleanup(patch.stop)

    @staticmethod
    def panes_with_tab():
        listed = desk.tmux(
            "list-panes", "-a", "-F", "#{pane_tty}\t#{pane_id}\t#{session_name}"
        ).stdout
        return {
            tty: (pane, session)
            for tty, pane, session in (line.split("\t") for line in listed.splitlines())
        }

    def run_desk(self, *argv):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = desk.main(list(argv))
        return code, out.getvalue()

    def test_the_stream_carries_on_with_the_new_conversation(self):
        code, said = self.run_desk("ls", "--json", "--all")
        self.assertEqual(code, 0, said)
        rows = {row["id"]: row for row in json.loads(said)}

        self.assertEqual(rows["shop/work"]["session_id"], "new-conv")
        self.assertEqual(rows["shop/work"]["state"], "busy")
        self.assertNotIn("new-conv", rows)
        self.assertIn("a-tab", rows)

        old, new = desk.read_json(desk.registry_file())["shop/work"]["history"]
        cleared_at = desk.epoch("2026-12-01T16:55:11Z")
        self.assertEqual((old["conversation"], old["ended"]), ("old-conv", cleared_at))
        self.assertEqual(
            (new["agent"], new["conversation"], new["started"], new["ended"]),
            ("claude", "new-conv", cleared_at, None),
        )

        # Listed again, nothing more moves.
        self.run_desk("ls", "--json")
        self.assertEqual(
            len(desk.read_json(desk.registry_file())["shop/work"]["history"]), 2
        )

    def test_move_refuses_a_stream_s_own_claude_after_a_clear(self):
        code, said = self.run_desk("move", "new-conv", "shop", "build")
        self.assertEqual(code, 1)
        self.assertIn("shop/work is a desk stream", said)
        self.assertIn("shop/work", desk.open_sessions())
        self.assertNotIn("shop/build", desk.read_json(desk.registry_file()))


@unittest.skipUnless(shutil.which("tmux"), "needs tmux")
class Runners(unittest.TestCase):
    """A stream runs under desk's own tmux runner, or under Agent of Empires (`--runner aoe`, or a project's
    default). The runner starts, parks, restores and attaches; desk reaches the agent through its pane either way.
    Runs a private tmux server and a stand-in aoe."""

    def setUp(self):
        self.home = tempfile.TemporaryDirectory()
        self.addCleanup(self.home.cleanup)
        self.folder = Path(self.home.name) / "repo"
        self.folder.mkdir()
        self.log = Path(self.home.name) / "aoe.log"
        patches = [
            mock.patch.dict(
                os.environ,
                {
                    "DESK_TMUX_SOCKET": f"desk-runners-{os.getpid()}",
                    "DESK_HOME": self.home.name,
                    "DESK_AOE": str(FIXTURES / "fake-aoe"),
                    "FAKE_AOE_LOG": str(self.log),
                    "SHELL": "/bin/bash",
                },
            ),
            mock.patch.object(desk, "agent_command", return_value=["sh", "-c", "cat"]),
            mock.patch.object(desk, "claude_agents", dict),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        self.addCleanup(lambda: desk.tmux("kill-server", check=False))
        desk.write_json(desk.config_file(), {"t": str(self.folder)})

    def run_desk(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = desk.main(list(args))
        return code, out.getvalue()

    def aoe_calls(self):
        return self.log.read_text().splitlines() if self.log.exists() else []

    def test_desk_s_own_runner_is_the_default(self):
        self.assertEqual(self.run_desk("new", "t", "a")[0], 0)
        entry = desk.read_json(desk.registry_file())["t/a"]
        self.assertEqual(desk.runner_of(entry), "tmux")
        self.assertIn("t/a", desk.open_sessions())
        self.assertEqual(self.aoe_calls(), [])

    def test_an_aoe_stream_is_started_parked_and_restored_by_aoe(self):
        code, said = self.run_desk(
            "new", "t", "a", "--runner", "aoe", "--", "--model", "claude-haiku-5-5"
        )
        self.assertEqual(code, 0, said)
        entry = desk.read_json(desk.registry_file())["t/a"]
        self.assertEqual((entry["runner"], entry["aoe"]), ("aoe", "1a2b3c4d5e6f7a8b"))
        self.assertEqual(desk.conversation_of(entry), "claude-conv-1")
        self.assertEqual(
            self.aoe_calls()[0],
            f"add {self.folder} -t t-a -c claude --launch --extra-args --model claude-haiku-5-5",
        )
        self.assertEqual(desk.session_name(entry), "aoe_t-a_1a2b3c4d")
        self.assertEqual(desk.state_of(entry, desk.open_sessions(), {})[0], "open")

        self.run_desk("park", "t/a")
        self.assertIn("session stop 1a2b3c4d5e6f7a8b", self.aoe_calls())
        entry = desk.read_json(desk.registry_file())["t/a"]
        self.assertEqual(desk.state_of(entry, desk.open_sessions(), {})[0], "parked")

        self.run_desk("restore", "t/a")
        self.assertIn("session start 1a2b3c4d5e6f7a8b", self.aoe_calls())
        self.assertIn("aoe_t-a_1a2b3c4d", desk.open_sessions())

    def test_a_project_can_default_to_aoe_and_a_stream_can_still_choose(self):
        self.run_desk("project", "t", "--runner", "aoe")
        self.run_desk("new", "t", "a")
        self.run_desk("new", "t", "b", "--runner", "tmux")
        registry = desk.read_json(desk.registry_file())
        self.assertEqual(
            (desk.runner_of(registry["t/a"]), desk.runner_of(registry["t/b"])),
            ("aoe", "tmux"),
        )
        self.assertEqual(
            desk.read_json(desk.config_file()),
            {"t": str(self.folder)},
            "the folder list keeps its shape",
        )

    def test_an_aoe_stream_is_reached_through_its_pane_and_marked_on_its_session(self):
        self.run_desk("new", "t", "a", "--runner", "aoe")
        self.assertEqual(self.run_desk("send", "t/a", "hello"), (0, "sent to t/a\n"))
        self.assertIn("hello", self.run_desk("capture", "t/a")[1])
        self.run_desk("mark", "t/a=working")
        self.assertEqual(
            desk.tmux(
                "show-options", "-v", "-t", "=aoe_t-a_1a2b3c4d:", "@desk"
            ).stdout.strip(),
            "working",
        )

    def test_an_aoe_pane_that_shows_a_shell_still_has_its_agent(self):
        # AoE runs Claude under a shell, so tmux reports the shell as the pane's command.
        self.run_desk("new", "t", "a", "--runner", "aoe")
        entry = desk.read_json(desk.registry_file())["t/a"]
        with mock.patch.object(desk, "agent_exited", return_value=True):
            self.assertEqual(desk.state_of(entry, desk.open_sessions(), {})[0], "open")

    def test_switching_harness_is_not_offered_for_aoe_streams_yet(self):
        self.run_desk("new", "t", "a", "--runner", "aoe")
        code, said = self.run_desk("switch", "t/a", "--to", "codex")
        self.assertEqual(code, 1)
        self.assertIn("runs under Agent of Empires", said)


@unittest.skipUnless(shutil.which("tmux"), "needs tmux")
class SplitWindow(unittest.TestCase):
    """A stream's window split with a shell beside the agent, the shell pane active: Desk still reaches
    the agent. Runs a private tmux server (DESK_TMUX_SOCKET)."""

    def setUp(self):
        self.home = tempfile.TemporaryDirectory()
        patches = [
            mock.patch.dict(
                os.environ,
                {
                    "DESK_TMUX_SOCKET": f"desk-test-{os.getpid()}",
                    "DESK_HOME": self.home.name,
                    "SHELL": "/bin/bash",
                },
            ),
            mock.patch.object(desk, "agent_command", return_value=FAKE_AGENT_CMD),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        self.addCleanup(self.home.cleanup)
        self.addCleanup(lambda: desk.tmux("kill-server", check=False))
        self.entry = {
            "id": "t/agent",
            "project": "t",
            "stream": "agent",
            "dir": self.home.name,
            "history": [desk.segment("claude", "s1")],
        }
        desk.write_json(desk.registry_file(), {"t/agent": self.entry})
        desk.start(self.entry, resume=False)
        self.until(lambda: "Enter to select" in self.screen(self.agent()))
        desk.tmux("split-window", "-t", "=t/agent:", "-c", self.home.name, "bash")
        self.shell = desk.tmux(
            "display-message", "-p", "-t", "=t/agent:", "#{pane_id}"
        ).stdout.strip()
        self.assertNotEqual(
            self.shell, self.agent(), "the shell pane is the active one"
        )

    def agent(self):
        return desk.open_sessions()["t/agent"]["pane"]

    def screen(self, pane):
        return desk.tmux("capture-pane", "-p", "-t", pane, check=False).stdout

    def until(self, ready, seconds=5):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if ready():
                return
            time.sleep(0.1)
        self.fail("timed out")

    def run_desk(self, *argv):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(desk.main(list(argv)), 0)
        return out.getvalue()

    def test_send_answer_capture_and_state_reach_the_agent_not_the_active_shell(self):
        self.assertEqual(
            desk.state_of(self.entry, desk.open_sessions(), {}), ("open", "")
        )

        plan = json.dumps([{"question": "Which size?", "options": 2, "picks": [2]}])
        self.run_desk("answer", "t/agent", plan)
        self.until(lambda: "picked 2" in self.screen(self.agent()))

        self.run_desk("send", "t/agent", "hello", "agent")
        self.until(lambda: "hello agent" in self.screen(self.agent()))
        self.run_desk("send", "t/agent", "again", "--interrupt")
        self.until(lambda: "again" in self.screen(self.agent()))

        self.assertIn("hello agent", self.run_desk("capture", "t/agent"))
        self.assertNotIn("hello", self.screen(self.shell))
        self.assertEqual(
            desk.state_of(self.entry, desk.open_sessions(), {}), ("open", "")
        )

    def test_a_stream_started_before_panes_were_marked_is_found_by_its_first_pane(self):
        agent = self.agent()
        desk.tmux("set-option", "-p", "-u", "-t", agent, desk.AGENT_MARK)
        self.assertEqual(self.agent(), agent)
        self.run_desk("send", "t/agent", "2")
        self.until(lambda: "picked 2" in self.screen(agent))
        marked = desk.tmux(
            "show-options", "-p", "-v", "-t", agent, desk.AGENT_MARK, check=False
        ).stdout
        self.assertEqual(marked.strip(), "1")


class ContainerIntegration(unittest.TestCase):
    def test_grouped_view_sessions_are_hidden_and_fold_activity_onto_target(self):
        fake_stdout = (
            "webapp/tasks\twebapp/tasks\t0\t1000\t%1\t1\t\tclaude\n"
            "_desk_v_42_0\twebapp/tasks\t1\t2500\t%1\t1\t\tclaude\n"
            "desk/app\t\t0\t900\t%2\t1\t\tclaude\n"
            "alpha/solo\t\t0\t800\t%3\t1\t\tclaude\n"
            "_desk_v_42_1\talpha/solo\t1\t2600\t%4\t1\t\tclaude"
        )
        fake = subprocess.CompletedProcess([], 0, stdout=fake_stdout, stderr="")
        with mock.patch.object(desk, "tmux", return_value=fake):
            sessions = desk.open_sessions()
        self.assertNotIn("_desk_v_42_0", sessions)
        self.assertNotIn("_desk_v_42_1", sessions)
        self.assertIn("webapp/tasks", sessions)
        self.assertTrue(sessions["webapp/tasks"]["attached"])
        self.assertEqual(sessions["webapp/tasks"]["touched_at"], 2500)
        self.assertFalse(sessions["desk/app"]["attached"])
        # Even when a target has empty session_group, a view grouped under its name still folds.
        self.assertTrue(sessions["alpha/solo"]["attached"])
        self.assertEqual(sessions["alpha/solo"]["touched_at"], 2600)

    def test_kill_session_tree_kills_target_then_detaches_and_kills_grouped_views(self):
        calls = []
        list_count = 0

        def fake_tmux(*args, check=True):
            nonlocal list_count
            calls.append(args)
            if args[:1] == ("list-sessions",):
                list_count += 1
                if list_count == 1:
                    stdout = (
                        "webapp/renamed\twebapp/old\n"
                        "_desk_v_99_1\twebapp/old\n"
                        "_desk_v_99_2\twebapp/renamed\n"
                        "_desk_v_99_3\tother/stream\n"
                        "other/stream\tother/stream"
                    )
                else:
                    # Simulate a view `_desk_v_99_4` attached in the race window before kill-session.
                    stdout = (
                        "_desk_v_99_1\twebapp/old\n"
                        "_desk_v_99_2\twebapp/renamed\n"
                        "_desk_v_99_4\twebapp/old\n"
                        "_desk_v_99_3\tother/stream\n"
                        "other/stream\tother/stream"
                    )
                return subprocess.CompletedProcess([], 0, stdout=stdout, stderr="")
            return subprocess.CompletedProcess([], 0, stdout="", stderr="")

        with mock.patch.object(desk, "tmux", side_effect=fake_tmux):
            desk.kill_session_tree("webapp/renamed")

        ops = [
            args
            for args in calls
            if args[:1] in (("kill-session",), ("detach-client",), ("set-option",))
        ]
        self.assertEqual(
            ops,
            [
                ("kill-session", "-t", "=webapp/renamed"),
                ("set-option", "-t", "=_desk_v_99_1:", "detach-on-destroy", "on"),
                ("kill-session", "-t", "=_desk_v_99_1"),
                ("set-option", "-t", "=_desk_v_99_2:", "detach-on-destroy", "on"),
                ("kill-session", "-t", "=_desk_v_99_2"),
                ("set-option", "-t", "=_desk_v_99_4:", "detach-on-destroy", "on"),
                ("kill-session", "-t", "=_desk_v_99_4"),
            ],
        )

    def test_kill_session_tree_does_not_segfault_tmux_with_paused_grouped_view(self):
        """Regression test for tmux 3.2a server_client_check_redraw SIGSEGV (curw == NULL).

        When a grouped `_desk_v_*` view has `destroy-unattached on` and its client is slow to
        ACK MSG_EXITING (simulated with SIGSTOP), calling `detach-client` + `kill-session`
        segfaults the entire tmux server. Forcing `detach-on-destroy on` and calling
        `kill-session` alone must keep the server alive and detach the client without
        migrating it onto another session.
        """
        import pty
        import signal

        sock = f"desk-test-segv-{os.getpid()}-{int(time.time() * 1000)}"
        env = {k: v for k, v in os.environ.items() if k not in ("TMUX", "TMUX_PANE")}
        env["TERM"] = "xterm-256color"

        def tm(*args):
            return subprocess.run(
                ["tmux", "-L", sock, *args],
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )

        tm("kill-server")
        clients = []
        fds = []
        try:
            self.assertEqual(tm("new-session", "-d", "-s", "other", "sleep", "60").returncode, 0)
            # Match Desk's global tmux/desk.conf setting.
            self.assertEqual(tm("set-option", "-g", "detach-on-destroy", "off").returncode, 0)
            self.assertEqual(tm("new-session", "-d", "-s", "victim", "sleep", "60").returncode, 0)

            # Attach two grouped views: one modern (detach-on-destroy on), one legacy (off).
            for idx, dod in enumerate(("on", "off")):
                m, s = pty.openpty()
                cmd = [
                    "tmux", "-L", sock,
                    "new-session", "-t", "=victim", "-s", f"_desk_v_reg_{idx}", ";",
                    "set-option", "status", "off", ";",
                    "set-option", "destroy-unattached", "on", ";",
                    "set-option", "detach-on-destroy", dod,
                ]
                clients.append(
                    subprocess.Popen(cmd, stdin=s, stdout=s, stderr=s, env=env, close_fds=True)
                )
                os.close(s)
                fds.append(m)

            deadline = time.time() + 3.0
            while time.time() < deadline:
                ls = tm("list-sessions", "-F", "#{session_name}").stdout.splitlines()
                if "_desk_v_reg_0" in ls and "_desk_v_reg_1" in ls:
                    break
                time.sleep(0.05)

            for c in clients:
                c.send_signal(signal.SIGSTOP)
            time.sleep(0.05)

            with mock.patch.dict(os.environ, {"DESK_TMUX_SOCKET": sock}):
                desk.kill_session_tree("victim")

            time.sleep(0.1)
            chk_stopped = tm("list-sessions", "-F", "#{session_name}")
            self.assertEqual(
                chk_stopped.returncode,
                0,
                f"tmux server crashed while views paused: {chk_stopped.stderr}",
            )

            for c in clients:
                c.send_signal(signal.SIGCONT)
            for c in clients:
                self.assertEqual(c.wait(timeout=3), 0)

            time.sleep(0.1)
            chk_after = tm("list-sessions", "-F", "#{session_name}")
            self.assertEqual(chk_after.returncode, 0)
            self.assertEqual(chk_after.stdout.strip().splitlines(), ["other"])
            self.assertEqual(
                tm("list-clients").stdout.strip(),
                "",
                "view client migrated to another session instead of detaching",
            )
        finally:
            for c in clients:
                try:
                    c.send_signal(signal.SIGCONT)
                except OSError:
                    pass
                try:
                    c.terminate()
                    c.wait(timeout=2)
                except (OSError, subprocess.TimeoutExpired):
                    pass
            for fd in fds:
                try:
                    os.close(fd)
                except OSError:
                    pass
            tm("kill-server")

    def test_cmd_reply_enforces_hop_limit_preserves_recipient_pending_and_rejects_corrupt_state(self):
        import argparse
        with tempfile.TemporaryDirectory() as tmp:
            desk_home = Path(tmp) / "desk"
            desk_home.mkdir()
            reg = {
                "proj/alpha": {"id": "proj/alpha", "dir": tmp, "agent": "claude", "runner": "tmux"},
                "proj/beta": {"id": "proj/beta", "dir": tmp, "agent": "agy", "runner": "tmux"},
                "proj/gamma": {"id": "proj/gamma", "dir": tmp, "agent": "claude", "runner": "tmux"},
            }
            (desk_home / "streams.json").write_text(json.dumps(reg))

            posted = []

            def fake_post(text, target_id, *, mode="next_pause", peer=True, notice=False):
                posted.append((target_id, mode, peer, notice, text))
                return True

            with mock.patch.dict(os.environ, {"DESK_HOME": str(desk_home), "DESK_URL": "http://127.0.0.1:4475"}):
                now_ts = int(desk.time.time())
                # Seed alpha with an unrelated pending request from gamma AND beta with a pending request from alpha.
                desk.write_peer_state("proj/alpha", {"from": "proj/gamma", "reply_to": "proj/gamma", "hop": 1, "ts": now_ts})
                desk.write_peer_state("proj/beta", {"from": "proj/alpha", "reply_to": "proj/alpha", "hop": 1, "ts": now_ts})

                ns = argparse.Namespace(stream="proj/beta", dry_run=False, text=["done"])
                with mock.patch.object(desk, "_post_cockpit_directive", side_effect=fake_post):
                    desk.cmd_reply(ns)

                self.assertEqual(len(posted), 1)
                self.assertEqual(posted[0][:4], ("proj/alpha", "next_pause", True, True))
                self.assertIn("(Reply from proj/beta · hop 2/2", posted[0][4])

                # Recipient alpha keeps its unrelated pending reply_to=proj/gamma alongside hop=2 guard.
                alpha_state = desk.read_peer_state("proj/alpha")
                self.assertEqual(alpha_state["reply_to"], "proj/gamma")
                self.assertEqual(alpha_state["last_reply_from"], "proj/beta")
                self.assertEqual(alpha_state["last_reply_hop"], 2)

                # Double-reply from beta is refused.
                with self.assertRaises(desk.Refused):
                    desk.cmd_reply(ns)

                # Corrupt peer-state fields raise Refused instead of crashing.
                desk.write_peer_state("proj/gamma", {"reply_to": "proj/alpha", "hop": "bad"})
                with self.assertRaises(desk.Refused):
                    desk.cmd_reply(argparse.Namespace(stream="proj/gamma", dry_run=False, text=["hi"]))

                # Peer state default home (DESK_HOME unset) matches handoff's desk_home().
            with mock.patch.dict(os.environ, {}, clear=False):
                os.environ.pop("DESK_HOME", None)
                self.assertEqual(
                    desk.peer_state_dir(),
                    Path.home() / ".local" / "state" / "desk" / "peer-state",
                )

    def test_cmd_reply_outside_tab_cwd_isolation_standalone_dry_run_and_http_err(self):
        import argparse
        import io
        import urllib.error

        with tempfile.TemporaryDirectory() as tmp:
            desk_home = Path(tmp) / "desk"
            desk_home.mkdir()
            reg = {
                "proj/alpha": {
                    "id": "proj/alpha",
                    "dir": tmp,
                    "agent": "claude",
                    "runner": "tmux",
                    "history": [{"agent": "claude", "conversation": "desk-conv-1111"}],
                },
                "proj/beta": {
                    "id": "proj/beta",
                    "dir": tmp,
                    "agent": "agy",
                    "runner": "tmux",
                    "history": [{"agent": "agy", "conversation": "agy-conv-2222"}],
                },
            }
            (desk_home / "streams.json").write_text(json.dumps(reg))

            # 1) Outside Claude tab sharing cwd with a single Desk stream must resolve to its tab UUID,
            #    NOT silently misroute to the co-located Desk stream via cwd!
            single_reg = {"proj/alpha": reg["proj/alpha"]}
            clean_env = {
                k: v
                for k, v in os.environ.items()
                if k not in ("DESK_STREAM", "TMUX", "TMUX_PANE")
            }
            clean_env["DESK_HOME"] = str(desk_home)
            with (
                mock.patch.dict(os.environ, clean_env, clear=True),
                mock.patch.object(desk, "_own_claude_pid", return_value=4242),
                mock.patch.object(
                    desk,
                    "claude_agents",
                    return_value={"tab-uuid-9999": {"sessionId": "tab-uuid-9999", "pid": 4242}},
                ),
                mock.patch.object(desk, "is_alive", return_value=True),
                mock.patch.object(Path, "cwd", return_value=Path(tmp)),
            ):
                self.assertEqual(desk._detect_reply_sender(single_reg, None), "tab-uuid-9999")

            # 2) Standalone `desk reply --dry-run` checks agent_exited as well as session existence.
            with mock.patch.dict(os.environ, {"DESK_HOME": str(desk_home)}, clear=False):
                os.environ.pop("DESK_URL", None)
                desk.write_peer_state(
                    "proj/beta",
                    {"from": "proj/alpha", "reply_to": "proj/alpha", "hop": 1, "ts": int(desk.time.time())},
                )
                with (
                    mock.patch.object(desk, "open_sessions", return_value={"proj/alpha": {"pane_cmd": "bash"}}),
                    mock.patch.object(desk, "session_name", return_value="proj/alpha"),
                    mock.patch.object(desk, "agent_exited", return_value=True),
                ):
                    with self.assertRaises(desk.Refused) as ctx:
                        desk.cmd_reply(argparse.Namespace(stream="proj/beta", dry_run=True, text=["hi"]))
                    self.assertIn("agent has exited", str(ctx.exception))

            # 3) HTTP error with valid JSON lacking `"error"` falls back to `"HTTP 502"` (never `"None"`).
            err = urllib.error.HTTPError(
                "http://127.0.0.1:4475/api/cockpit/directive",
                502,
                "Bad Gateway",
                {},
                io.BytesIO(b'{"status":"bad"}'),
            )
            with (
                mock.patch.dict(os.environ, {"DESK_URL": "http://127.0.0.1:4475"}),
                mock.patch("urllib.request.urlopen", side_effect=err),
            ):
                with self.assertRaises(desk.Refused) as ctx:
                    desk._post_cockpit_directive("hi", "proj/alpha")
                self.assertEqual(str(ctx.exception), "Desk refused: HTTP 502")

            # 4) Live-renamed stream: stale DESK_STREAM with leftover peer-state file must NOT
            #    shadow TMUX_PANE's renamed stream id; _rename_peer_state migrates state and
            #    _remove_peer_state removes it.
            with mock.patch.dict(os.environ, {"DESK_HOME": str(desk_home)}, clear=False):
                desk.write_peer_state("proj/old", {"from": "proj/beta", "reply_to": "proj/beta", "hop": 1})
                desk.write_peer_state("proj/beta", {"from": "proj/old", "reply_to": "proj/old", "hop": 1})
                renamed_reg = {
                    "proj/new": {
                        "id": "proj/new",
                        "dir": tmp,
                        "agent": "claude",
                        "runner": "tmux",
                        "history": [{"agent": "claude"}],
                    }
                }
                with (
                    mock.patch.dict(
                        os.environ,
                        {"DESK_HOME": str(desk_home), "DESK_STREAM": "proj/old", "TMUX_PANE": "%9"},
                        clear=False,
                    ),
                    mock.patch.object(
                        desk,
                        "tmux",
                        return_value=subprocess.CompletedProcess([], 0, stdout="proj/new\t\n", stderr=""),
                    ),
                    mock.patch.object(desk, "session_name", return_value="proj/new"),
                ):
                    self.assertEqual(desk._detect_reply_sender(renamed_reg, None), "proj/new")

                desk._rename_peer_state("proj/old", "proj/new")
                self.assertFalse(desk.peer_state_path("proj/old").exists())
                self.assertEqual(desk.read_peer_state("proj/new").get("reply_to"), "proj/beta")
                self.assertEqual(desk.read_peer_state("proj/beta").get("reply_to"), "proj/new")
                desk._remove_peer_state("proj/new")
                self.assertFalse(desk.peer_state_path("proj/new").exists())

            # 5) _probe_live_gemini works without a token file (macOS Keychain / Secret Service)
            #    as long as agy_home() exists, prepends an ephemeral 0700 nobrowser dir, cleans it up,
            #    and skips uninitialized homes.
            now = desk.datetime.datetime(2026, 12, 9, 12, 0, tzinfo=desk.datetime.timezone.utc)
            fake_agy = Path(tmp) / "agy"
            fake_agy.write_text("#!/bin/sh\nexit 0\n")
            fake_agy.chmod(0o755)
            agy_dir = Path(tmp) / "agy-home"
            with (
                mock.patch.dict(os.environ, {"DESK_AGY_HOME": str(agy_dir)}, clear=False),
                mock.patch.object(desk.shutil, "which", side_effect=lambda n: str(fake_agy) if n == "agy" else "/usr/bin/false"),
                mock.patch.object(desk.subprocess, "run") as run_mock,
            ):
                os.environ.pop("JETSKI_OAUTH_TOKEN", None)
                self.assertEqual(desk._probe_live_gemini(now), [])
                run_mock.assert_not_called()

                agy_dir.mkdir()
                run_mock.return_value = subprocess.CompletedProcess(
                    [], 0, stdout="Gemini\t5-hour Remaining\t80%\t2h 0m\n", stderr=""
                )
                windows = desk._probe_live_gemini(now)
                self.assertEqual(len(windows), 1)
                self.assertEqual(windows[0]["used"], 20)
                env_passed = run_mock.call_args.kwargs["env"]
                self.assertEqual(env_passed["NO_BROWSER"], "1")
                stub_dir = Path(env_passed["PATH"].split(":")[0])
                self.assertEqual(stub_dir.name, "nobrowser")
                self.assertFalse(stub_dir.exists())

    def test_capture_screens_parses_batched_panes(self):
        def fake_tmux(*args, check=True):
            sentinel = args[2].replace("%%", "%")[: -len("%1")]
            out = f"{sentinel}%1\nline a\nesc to cancel\n{sentinel}%2\nidle prompt\n"
            return subprocess.CompletedProcess([], 0, stdout=out, stderr="")

        with mock.patch.object(desk, "tmux", side_effect=fake_tmux):
            captured = desk.capture_screens(["%1", "%2", "%1"])
        self.assertEqual(captured["%1"], "line a\nesc to cancel")
        self.assertEqual(captured["%2"], "idle prompt")

    def test_no_args_and_wall_dispatch_to_desk_ui(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "state"
            fake_bin = Path(tmp) / "desk-ui"
            fake_bin.write_text("#!/bin/sh\nexit 0\n")
            fake_bin.chmod(0o755)
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "DESK_HOME": str(state),
                        "DESK_UI_BIN": str(fake_bin),
                        "DESK_STREAM": "",
                        "DESK_UI": "",
                        "TMUX": "",
                    },
                ),
                mock.patch.object(desk.os, "kill") as kill_mock,
                mock.patch.object(os, "execvp") as execvp,
            ):
                desk.main([])
                kill_mock.assert_not_called()
                execvp.assert_called_once_with(
                    str(fake_bin), [str(fake_bin), "--mode", "focus"]
                )
            with (
                mock.patch.dict(
                    os.environ,
                    {"DESK_HOME": str(state), "DESK_UI_BIN": str(fake_bin)},
                ),
                mock.patch.object(desk.os, "kill") as kill_mock,
                mock.patch.object(os, "execvp") as execvp,
            ):
                desk.main(["wall", "--popup", "--client", "/dev/pts/1"])
                kill_mock.assert_not_called()
                execvp.assert_called_once_with(
                    str(fake_bin),
                    [
                        str(fake_bin),
                        "--mode",
                        "wall",
                        "--popup",
                        "--client",
                        "/dev/pts/1",
                    ],
                )

    def test_missing_desk_ui_binary_refuses_cleanly(self):
        with tempfile.TemporaryDirectory() as tmp:
            err = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "DESK_HOME": str(Path(tmp) / "state"),
                        "DESK_UI_BIN": "/nonexistent/desk-ui",
                        "DESK_STREAM": "",
                        "DESK_UI": "",
                        "TMUX": "",
                    },
                ),
                contextlib.redirect_stderr(err),
            ):
                self.assertEqual(desk.main(["ui"]), 1)
            self.assertIn("not built yet", err.getvalue())

    def test_project_mkdir_creates_missing_folder_and_refuses_without_flag(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / "brand-new" / "repo"
            err = io.StringIO()
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(root / "state")}),
                contextlib.redirect_stderr(err),
            ):
                self.assertEqual(desk.main(["project", "newproj", str(target)]), 1)
            self.assertIn("--mkdir", err.getvalue())
            self.assertFalse(target.exists())

            out = io.StringIO()
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(root / "state")}),
                contextlib.redirect_stdout(out),
            ):
                self.assertEqual(
                    desk.main(["project", "newproj", str(target), "--mkdir"]), 0
                )
            self.assertTrue(target.is_dir())
            self.assertIn("newproj", out.getvalue())

    def test_shell_writes_request_wakes_ui_socket_rejects_newlines_and_clears(self):
        import socket

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            proj_dir = root / "proj"
            proj_dir.mkdir(parents=True)
            desk.write_json(
                state / "streams.json",
                {
                    "p/dev": {
                        "id": "p/dev",
                        "project": "p",
                        "stream": "dev",
                        "dir": str(proj_dir),
                        "history": [{"agent": "claude"}],
                    }
                },
            )
            sock_path = state / "ui-wake-99999.sock"
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
            srv.bind(str(sock_path))
            srv.settimeout(1.0)
            try:
                # 1) Multi-line cmd must be rejected (never auto-executes).
                err = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state)}),
                    contextlib.redirect_stderr(err),
                ):
                    self.assertEqual(
                        desk.main(
                            ["shell", "p/dev", "--cmd", "sudo id\nwhoami", "--note", "bad"]
                        ),
                        1,
                    )
                self.assertIn("single line", err.getvalue())

                # 2) Valid single-line request via DESK_STREAM auto-detect writes JSON & wakes socket!
                out = io.StringIO()
                with (
                    mock.patch.dict(
                        os.environ, {"DESK_HOME": str(state), "DESK_STREAM": "p/dev"}
                    ),
                    contextlib.redirect_stdout(out),
                ):
                    self.assertEqual(
                        desk.main(
                            [
                                "shell",
                                "--note",
                                "Restart nginx",
                                "--cmd",
                                "sudo systemctl restart nginx",
                            ]
                        ),
                        0,
                    )
                self.assertIn("opened companion shell in desk TUI for p/dev", out.getvalue())
                ping = srv.recv(16)
                self.assertEqual(ping, b"1")

                # 3) --list --json reports pending request cleanly.
                list_out = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state)}),
                    contextlib.redirect_stdout(list_out),
                ):
                    self.assertEqual(desk.main(["shell", "--list", "--json"]), 0)
                listed = json.loads(list_out.getvalue())
                self.assertEqual(len(listed), 1)
                self.assertEqual(listed[0]["stream"], "p/dev")
                self.assertEqual(listed[0]["cmd"], "sudo systemctl restart nginx")
                self.assertEqual(listed[0]["note"], "Restart nginx")

                # 4) --expect and --on-done validate and persist in request JSON.
                bad_exp = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state), "DESK_STREAM": "p/dev"}),
                    contextlib.redirect_stderr(bad_exp),
                ):
                    self.assertEqual(desk.main(["shell", "--expect", "  |  "]), 1)
                    self.assertEqual(desk.main(["shell", "--expect", "line1\nline2"]), 1)

                watch_out = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state), "DESK_STREAM": "p/dev"}),
                    contextlib.redirect_stdout(watch_out),
                ):
                    self.assertEqual(
                        desk.main(
                            [
                                "shell",
                                "--note",
                                "Auth login",
                                "--cmd",
                                "gh auth login",
                                "--expect",
                                "Logged in as *|AUTH_OK",
                                "--on-done",
                            ]
                        ),
                        0,
                    )
                self.assertIn("watching for: Logged in as *|AUTH_OK", watch_out.getvalue())
                self.assertIn("reply on done", watch_out.getvalue())
                self.assertEqual(srv.recv(16), b"1")
                requests = [json.loads(p.read_text()) for p in (state / "shell-requests").glob("*.json")]
                self.assertEqual(len(requests), 2)
                saved_watch = next(row for row in requests if row.get("expect"))
                self.assertEqual(saved_watch["expect"], "Logged in as *|AUTH_OK")
                self.assertTrue(saved_watch["on_done"])

                # 4b) --run and --close validate, guard sensitive cmds, and persist cleanly.
                bad_run = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state), "DESK_STREAM": "p/dev"}),
                    contextlib.redirect_stderr(bad_run),
                ):
                    self.assertEqual(desk.main(["shell", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "echo hi", "--close"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "sudo id", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "/usr/bin/sudo id", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "'sudo' id", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "git push origin main", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "git -C repo push", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "rm -rf /tmp/x", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "rm -r -f /tmp/x", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "rm -rv -f /tmp/x", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "Remove-Item -Recurse -Force C:\\x", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "Remove-Item -r -fo C:\\x", "--run"]), 1)
                    self.assertEqual(desk.main(["shell", "--cmd", "Start-Process ps -Verb 'RunAs'", "--run"]), 1)
                # Non-sensitive hyphenated filenames with rm must NOT be falsely blocked.
                for safe_cmd in (
                    "rm my-folder",
                    "rm build-artifact.zip",
                    "rm -f test-report.log",
                    "rm -r my-file",
                ):
                    self.assertIsNone(desk._SENSITIVE_AUTO_RUN_RE.search(safe_cmd), safe_cmd)

                run_out = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state), "DESK_STREAM": "p/dev"}),
                    contextlib.redirect_stdout(run_out),
                ):
                    self.assertEqual(
                        desk.main(
                            [
                                "shell",
                                "--note",
                                "Run check",
                                "--cmd",
                                "echo ok",
                                "--run",
                                "--on-done",
                            ]
                        ),
                        0,
                    )
                self.assertIn("running: echo ok", run_out.getvalue())
                self.assertIn("auto-close", run_out.getvalue())
                self.assertEqual(srv.recv(16), b"1")
                requests2 = [json.loads(p.read_text()) for p in (state / "shell-requests").glob("*.json")]
                saved_run = next(row for row in requests2 if row.get("auto_run"))
                self.assertTrue(saved_run["auto_run"])
                self.assertTrue(saved_run["close_on_done"])
                self.assertTrue(saved_run["on_done"])

                list_txt = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state)}),
                    contextlib.redirect_stdout(list_txt),
                ):
                    self.assertEqual(desk.main(["shell", "--list"]), 0)
                self.assertIn("auto_run", list_txt.getvalue())
                self.assertIn("close_on_done", list_txt.getvalue())

                # 5) --clear removes the pending file.
                clr_out = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state)}),
                    contextlib.redirect_stdout(clr_out),
                ):
                    self.assertEqual(desk.main(["shell", "p/dev", "--clear"]), 0)
                self.assertFalse(list((state / "shell-requests").glob("*.json")))
            finally:
                srv.close()

    def test_usage_reads_local_db_computes_reset_alerts_and_parses_agy_output(self):
        import datetime
        import sqlite3

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            state.mkdir()
            db_path = state / "desk.db"
            now = datetime.datetime.now(datetime.timezone.utc)
            future = (now + datetime.timedelta(hours=10)).strftime("%Y-%m-%dT%H:%M:%S")
            past = (now - datetime.timedelta(hours=2)).strftime("%Y-%m-%dT%H:%M:%S")
            read_ts = (now - datetime.timedelta(minutes=5)).strftime("%Y-%m-%dT%H:%M:%S")

            conn = sqlite3.connect(db_path)
            conn.execute(
                'CREATE TABLE usage_readings ("id" INTEGER PRIMARY KEY, "source" TEXT, "plan" TEXT, "window" TEXT, "used" NUMERIC, "resets_at" TEXT, "read_at" TEXT)'
            )
            conn.executemany(
                "INSERT INTO usage_readings (source, plan, window, used, resets_at, read_at) VALUES (?, ?, ?, ?, ?, ?)",
                [
                    ("claude", "claude", "7-day", 92, future, read_ts),
                    ("gemini", "gemini", "5-hour", 15, future, read_ts),
                    ("codex", "codex", "5-hour", 40, past, read_ts),
                ],
            )
            conn.commit()
            conn.close()

            desk.write_json(
                state / "config.json",
                {
                    "harnesses": {
                        "local-gpu": {
                            "binary": "claude-local",
                            "claude_like": True,
                            "exclusive_slot": "gpu",
                            "label": "Local GPU",
                        }
                    }
                },
            )
            desk.write_json(
                state / "streams.json",
                {
                    "p/s1": {
                        "id": "p/s1",
                        "project": "p",
                        "stream": "s1",
                        "dir": str(root),
                        "history": [{"agent": "claude"}],
                    }
                },
            )

            out_json = io.StringIO()
            out_table = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "DESK_HOME": str(state),
                        "DESK_CODEX_SESSIONS": str(root / "no-codex"),
                    },
                ),
                mock.patch.object(desk, "open_sessions", return_value={}),
            ):
                with contextlib.redirect_stdout(out_json):
                    self.assertEqual(desk.main(["usage", "--json"]), 0)
                with contextlib.redirect_stdout(out_table):
                    self.assertEqual(desk.main(["usage"]), 0)

            payload = json.loads(out_json.getvalue())
            by_id = {p["id"]: p for p in payload["plans"]}
            self.assertEqual(by_id["claude"]["windows"][0]["used"], 92)
            self.assertEqual(by_id["gemini"]["windows"][0]["used"], 15)
            self.assertTrue(by_id["codex"]["windows"][0]["reset"])
            self.assertTrue(any("Claude" in a["text"] for a in payload["alerts"]))
            self.assertIn("Gemini (agy)", out_table.getvalue())
            self.assertIn("Local GPU", out_table.getvalue())

            # Verify agy multi-space, tab-separated, and 100%-remaining (no reset timestamp) output.
            sample_agy = (
                "Quota:\n"
                "Gemini Models          Weekly Limit Remaining     41%   2026-12-08 12:56 EET\n"
                "Gemini Models          Five Hour Limit Remaining  93%   2026-12-05 16:11 EET\n"
            )
            parsed = desk._parse_agy_usage_output(sample_agy, now)
            self.assertEqual(len(parsed), 2)
            self.assertEqual(parsed[0]["name"], "weekly")
            self.assertEqual(parsed[0]["used"], 59)
            self.assertEqual(parsed[1]["name"], "5-hour")
            self.assertEqual(parsed[1]["used"], 7)

            sample_agy_full = (
                "Gemini Models\tWeekly Limit Remaining\t100%\t\n"
                "Gemini Models\tFive Hour Limit Remaining\t100%\n"
                "Claude and GPT models\tWeekly Limit Remaining\t100%\t\n"
            )
            parsed_full = desk._parse_agy_usage_output(sample_agy_full, now)
            self.assertEqual(len(parsed_full), 2)
            self.assertEqual(parsed_full[0]["name"], "weekly")
            self.assertEqual(parsed_full[0]["used"], 0)
            self.assertIsNone(parsed_full[0]["resets_at"])
            self.assertEqual(parsed_full[1]["name"], "5-hour")
            self.assertEqual(parsed_full[1]["used"], 0)

            # Verify custom agy_like harness links to the shared gemini plan without
            # displacing agy as primary harness in `desk usage`, while endpoint-backed
            # custom harnesses with health_url keep their endpoint meter.
            desk.write_json(
                state / "config.json",
                {
                    "harnesses": {
                        "gui": {
                            "binary": "agy-gui",
                            "agy_like": True,
                            "label": "Fast GUI (Helium)",
                        },
                        "remote-cl": {
                            "binary": "claude-remote",
                            "claude_like": True,
                            "health_url": "http://127.0.0.1:1/health",
                            "label": "Remote Claude",
                        },
                    }
                },
            )
            out_shared_json = io.StringIO()
            out_shared_tbl = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "DESK_HOME": str(state),
                        "DESK_CODEX_SESSIONS": str(root / "no-codex"),
                    },
                ),
                mock.patch.object(desk, "open_sessions", return_value={}),
                mock.patch.object(desk, "_try_phoenix_usage", return_value=None),
                mock.patch.object(
                    desk,
                    "probe_harness_health",
                    return_value={"online": True, "loaded": True, "model": "vllm-70b"},
                ),
            ):
                with contextlib.redirect_stdout(out_shared_json):
                    self.assertEqual(desk.main(["usage", "--json"]), 0)
                with contextlib.redirect_stdout(out_shared_tbl):
                    self.assertEqual(desk.main(["usage"]), 0)
            shared_payload = json.loads(out_shared_json.getvalue())
            gui_row = next(h for h in shared_payload["harnesses"] if h["id"] == "gui")
            self.assertEqual(gui_row["plan_id"], "gemini")
            self.assertEqual(gui_row["peak_used"], 15)
            remote_row = next(h for h in shared_payload["harnesses"] if h["id"] == "remote-cl")
            self.assertIsNone(remote_row["plan_id"])
            self.assertIn("Fast GUI (Helium)", out_shared_tbl.getvalue())
            self.assertIn("shares plan", out_shared_tbl.getvalue())
            self.assertIn("uses Gemini (agy) quota", out_shared_tbl.getvalue())
            self.assertIn("Remote Claude", out_shared_tbl.getvalue())
            self.assertIn("vllm-70b", out_shared_tbl.getvalue())

            # Verify _probe_live_claude runs with -p, NO_BROWSER=1, nobrowser first in PATH.
            fake_claude = root / "fake-claude"
            fake_claude.write_text(
                """#!/bin/sh
[ "$1" = "-p" ] || exit 1
[ "$NO_BROWSER" = "1" ] || exit 1
case "$PATH" in
  */nobrowser:*) ;;
  *) exit 1 ;;
esac
grep -q '"subtype": "get_usage"' || grep -q '"subtype":"get_usage"' || exit 1
printf '{"type":"control_response","response":{"subtype":"success","request_id":"usage","response":{"rate_limits":{"seven_day":{"utilization":42,"resets_at":"2099-01-01T00:00:00Z"}}}}}\\n'
""",
                encoding="utf-8",
            )
            fake_claude.chmod(0o755)
            with mock.patch.dict(os.environ, {"DESK_CLAUDE_BIN": str(fake_claude)}):
                probed_cl = desk._probe_live_claude(now)
            self.assertIn("claude", probed_cl)
            self.assertEqual(probed_cl["claude"][1][0]["used"], 42)

    def test_codex_live_usage_probe_overrides_stale_rollouts_and_fallback_skips_empty_rollout(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            state.mkdir()
            sessions = root / "codex-sessions" / "2026" / "12" / "25"
            sessions.mkdir(parents=True)

            future_ts = int(time.time()) + 2 * 86_400
            stale_rollout = sessions / "rollout-2026-12-25T00-00-00-stale.jsonl"
            empty_rollout = sessions / "rollout-2026-12-25T01-00-00-empty.jsonl"
            stale_rollout.write_text(
                json.dumps(
                    {
                        "timestamp": "2026-12-25T00:00:00Z",
                        "payload": {
                            "rate_limits": {
                                "primary": {
                                    "used_percent": 56.0,
                                    "window_minutes": 10080,
                                    "resets_at": future_ts,
                                }
                            }
                        },
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            empty_rollout.write_text(
                json.dumps({"timestamp": "2026-12-25T01:00:00Z", "payload": {}}) + "\n",
                encoding="utf-8",
            )
            os.utime(stale_rollout, (1_700_000_000, 1_700_000_000))
            os.utime(empty_rollout, (1_700_003_600, 1_700_003_600))

            # Persistent server stub that emits a notification + response in the same write
            # and stays open (regression for buffered readline() + select() deadlock).
            fake_codex = root / "fake-codex"
            fake_codex.write_text(
                f"""#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*|*'"method": "initialize"'*)
      printf '{{"method":"configWarning","params":{{}}}}\\n{{"id":1,"result":{{"userAgent":"fake-codex/0.1"}}}}\\n'
      ;;
    *'"method":"account/rateLimits/read"'*|*'"method": "account/rateLimits/read"'*)
      printf '{{"id":2,"method":"server/ping","params":{{}}}}\\n{{"id":2,"result":{{"rateLimits":{{"limitId":"codex","primary":{{"usedPercent":91,"windowDurationMins":10080,"resetsAt":{future_ts}}},"secondary":null}}}}}}\\n'
      sleep 30
      ;;
  esac
done
""",
                encoding="utf-8",
            )
            fake_codex.chmod(0o755)

            env = {
                "DESK_HOME": str(state),
                "DESK_CODEX_SESSIONS": str(root / "codex-sessions"),
                "DESK_CODEX_BIN": str(fake_codex),
            }
            with (
                mock.patch.dict(os.environ, env),
                mock.patch.object(desk, "open_sessions", return_value={}),
                mock.patch.object(desk, "_try_phoenix_usage", return_value=None),
                mock.patch.object(desk, "_probe_live_claude", return_value={}),
                mock.patch.object(desk, "_probe_live_gemini", return_value=[]),
            ):
                # 1) Rollout fallback skips the newer empty rollout file and still finds 56%.
                _, rollout_wins = desk._read_codex_latest_rate_limits()
                self.assertEqual(len(rollout_wins), 1)
                self.assertEqual(rollout_wins[0]["used"], 56)

                # 2) Live --refresh probes codex app-server (91%), overriding stale rollout (56%),
                #    and caches it so subsequent non-refresh local calls also report 91%.
                out_refresh = io.StringIO()
                with contextlib.redirect_stdout(out_refresh):
                    self.assertEqual(desk.main(["usage", "--refresh", "--json"]), 0)
                refreshed = json.loads(out_refresh.getvalue())
                codex_plan = next(p for p in refreshed["plans"] if p["id"] == "codex")
                self.assertEqual(codex_plan["windows"][0]["used"], 91)
                self.assertTrue(any("Codex" in a["text"] for a in refreshed["alerts"]))

                out_cached = io.StringIO()
                with contextlib.redirect_stdout(out_cached):
                    self.assertEqual(desk.main(["usage", "--json"]), 0)
                cached = json.loads(out_cached.getvalue())
                codex_cached = next(p for p in cached["plans"] if p["id"] == "codex")
                self.assertEqual(codex_cached["windows"][0]["used"], 91)

                # 3) A subsequent failed --refresh must preserve the cached 91% over stale 56% rollout.
                out_failed_refresh = io.StringIO()
                with (
                    mock.patch.object(desk, "_probe_live_codex", return_value=[]),
                    contextlib.redirect_stdout(out_failed_refresh),
                ):
                    self.assertEqual(desk.main(["usage", "--refresh", "--json"]), 0)
                failed_refreshed = json.loads(out_failed_refresh.getvalue())
                codex_preserved = next(p for p in failed_refreshed["plans"] if p["id"] == "codex")
                self.assertEqual(codex_preserved["windows"][0]["used"], 91)

    def test_init_bootstraps_config_project_and_bundled_skill(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj = root / "myapp"
            proj.mkdir()
            state = root / "state"
            out = io.StringIO()
            with (
                mock.patch.dict(
                    os.environ,
                    {"HOME": str(root), "DESK_HOME": str(state)},
                ),
                contextlib.redirect_stdout(out),
            ):
                self.assertEqual(
                    desk.main(["init", "--project", "myapp", str(proj)]), 0
                )
            self.assertTrue((state / "config.json").is_file())
            self.assertEqual(
                desk.read_json(state / "projects.json"), {"myapp": str(proj.resolve())}
            )
            self.assertTrue((root / ".agents" / "skills" / "desk" / "SKILL.md").is_file())
            self.assertTrue((root / ".claude" / "skills" / "desk").is_symlink())

    def test_probe_harness_health_shapes_and_usage_rendering(self):
        import http.server
        import socket
        import threading

        state_box = {"status": 200, "body": {}}

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                raw = json.dumps(state_box["body"]).encode()
                self.send_response(state_box["status"])
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def log_message(self, _fmt, *_args):
                pass

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = srv.server_address[1]
        thread = threading.Thread(target=srv.serve_forever, daemon=True)
        thread.start()
        try:
            url = f"http://127.0.0.1:{port}/health"

            # 1) Local-server JSON with loaded + model + max_context
            state_box["status"] = 200
            state_box["body"] = {
                "status": "ok",
                "loaded": True,
                "model": "demo-35b-a3b-ud-q4_k_xl",
                "max_context": 262144,
            }
            h = desk.probe_harness_health(url)
            self.assertEqual(
                h,
                {
                    "online": True,
                    "loaded": True,
                    "model": "demo-35b-a3b-ud-q4_k_xl",
                    "max_context": 262144,
                },
            )

            # 2) OpenAI /v1/models shape
            state_box["body"] = {"object": "list", "data": [{"id": "openai-local-70b"}]}
            h = desk.probe_harness_health(url)
            self.assertTrue(h["online"])
            self.assertTrue(h["loaded"])
            self.assertEqual(h["model"], "openai-local-70b")

            # 3) Ollama /api/ps shape
            state_box["body"] = {
                "models": [{"name": "ollama-coder:32b", "context_length": 65536}]
            }
            h = desk.probe_harness_health(url)
            self.assertTrue(h["online"])
            self.assertTrue(h["loaded"])
            self.assertEqual(h["model"], "ollama-coder:32b")
            self.assertEqual(h["max_context"], 65536)

            # 4) Server online but no model loaded
            state_box["body"] = {"status": "ok", "loaded": False, "model": None}
            h = desk.probe_harness_health(url)
            self.assertTrue(h["online"])
            self.assertFalse(h["loaded"])
            self.assertIsNone(h["model"])

            # 5) HTTP 500 -> offline
            state_box["status"] = 500
            state_box["body"] = {"status": "error"}
            self.assertFalse(desk.probe_harness_health(url)["online"])

            # 6) Non-HTTP scheme is rejected safely
            self.assertFalse(desk.probe_harness_health("file:///etc/passwd")["online"])

            # 7) End-to-end `desk usage` online vs offline rendering
            state_box["status"] = 200
            state_box["body"] = {
                "status": "ok",
                "loaded": True,
                "model": "demo-35b-a3b-ud-q4_k_xl",
                "max_context": 262144,
            }
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                state = root / "state"
                state.mkdir()
                desk.write_json(
                    state / "config.json",
                    {
                        "harnesses": {
                            "local-gpu": {
                                "binary": "claude-local",
                                "claude_like": True,
                                "exclusive_slot": "gpu",
                                "health_url": url,
                                "label": "Local GPU",
                            }
                        }
                    },
                )
                with (
                    mock.patch.dict(
                        os.environ,
                        {
                            "DESK_HOME": str(state),
                            "DESK_CODEX_SESSIONS": str(root / "no-codex"),
                        },
                    ),
                    mock.patch.object(desk, "open_sessions", return_value={}),
                ):
                    out_on = io.StringIO()
                    with contextlib.redirect_stdout(out_on):
                        self.assertEqual(desk.main(["usage"]), 0)
                    txt_on = out_on.getvalue()
                    self.assertIn("free", txt_on)
                    self.assertIn("256k ctx", txt_on)
                    self.assertIn("demo-35b-a3b-ud-q4_k_xl", txt_on)

                # Closed TCP port -> offline
                sock = socket.socket()
                sock.bind(("127.0.0.1", 0))
                dead_port = sock.getsockname()[1]
                sock.close()
                desk.write_json(
                    state / "config.json",
                    {
                        "harnesses": {
                            "local-gpu": {
                                "binary": "claude-local",
                                "claude_like": True,
                                "exclusive_slot": "gpu",
                                "health_url": f"http://127.0.0.1:{dead_port}/health",
                                "label": "Local GPU",
                            }
                        }
                    },
                )
                with (
                    mock.patch.dict(
                        os.environ,
                        {
                            "DESK_HOME": str(state),
                            "DESK_CODEX_SESSIONS": str(root / "no-codex"),
                        },
                    ),
                    mock.patch.object(desk, "open_sessions", return_value={}),
                ):
                    out_off = io.StringIO()
                    with contextlib.redirect_stdout(out_off):
                        self.assertEqual(desk.main(["usage"]), 0)
                    txt_off = out_off.getvalue()
                    self.assertIn("offline", txt_off)
                    self.assertIn("server offline", txt_off)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_restore_and_switch_enforce_gpu_slot_and_support_custom_claude_like(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            proj = root / "repo"
            state.mkdir()
            proj.mkdir()
            desk.write_json(
                state / "config.json",
                {
                    "harnesses": {
                        "local-gpu": {
                            "binary": "claude-local",
                            "claude_like": True,
                            "exclusive_slot": "gpu",
                            "label": "Local GPU",
                        }
                    }
                },
            )
            desk.write_json(
                state / "streams.json",
                {
                    "p/gpu1": {
                        "id": "p/gpu1",
                        "project": "p",
                        "stream": "gpu1",
                        "dir": str(proj),
                        "history": [desk.segment("local-gpu", "11111111-1111-1111-1111-111111111111")],
                        "parked": True,
                    },
                    "p/gpu2": {
                        "id": "p/gpu2",
                        "project": "p",
                        "stream": "gpu2",
                        "dir": str(proj),
                        "history": [desk.segment("local-gpu", "22222222-2222-2222-2222-222222222222")],
                        "parked": True,
                    },
                    "p/cl": {
                        "id": "p/cl",
                        "project": "p",
                        "stream": "cl",
                        "dir": str(proj),
                        "history": [desk.segment("claude", "33333333-3333-3333-3333-333333333333")],
                        "parked": True,
                    },
                },
            )
            started: list[tuple[str, list[str] | None]] = []

            def fake_start(entry, resume, extra=None, prompt=None, yolo=False):
                started.append((entry["id"], extra))

            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}),
                mock.patch.object(desk, "start", side_effect=fake_start),
                mock.patch.object(desk, "ask_desk", return_value=None),
                mock.patch.object(desk, "tmux", return_value=mock.Mock(stdout="")),
            ):
                # 1) Single restore refused when GPU slot is already held by p/gpu1.
                err = io.StringIO()
                with (
                    mock.patch.object(
                        desk,
                        "open_sessions",
                        return_value={"p/gpu1": {"attached": False, "command": "node"}},
                    ),
                    contextlib.redirect_stderr(err),
                ):
                    self.assertEqual(desk.main(["restore", "p/gpu2"]), 1)
                self.assertIn("p/gpu1 is using it", err.getvalue())
                self.assertEqual(started, [])

                # 2) Batch restore starts p/gpu1 then blocks p/gpu2 in the same command.
                out_batch = io.StringIO()
                with (
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    contextlib.redirect_stdout(out_batch),
                ):
                    self.assertEqual(desk.main(["restore", "p/gpu1", "p/gpu2"]), 1)
                self.assertEqual([s[0] for s in started], ["p/gpu1"])
                self.assertIn("p/gpu2 not restored", out_batch.getvalue())
                self.assertIn("p/gpu1 is using it", out_batch.getvalue())

                # 3) Switch claude -> local-gpu refused when p/gpu1 holds the GPU slot.
                started.clear()
                err_sw = io.StringIO()
                with (
                    mock.patch.object(
                        desk,
                        "open_sessions",
                        return_value={"p/gpu1": {"attached": False, "command": "node"}},
                    ),
                    contextlib.redirect_stderr(err_sw),
                ):
                    self.assertEqual(desk.main(["switch", "p/cl", "--to", "local-gpu"]), 1)
                self.assertIn("p/gpu1 is using it", err_sw.getvalue())

                # 4) Switch claude -> local-gpu with a note writes handoff and uses Claude read-only flags on parked --wait.
                out_sw = io.StringIO()
                with (
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    contextlib.redirect_stdout(out_sw),
                ):
                    self.assertEqual(
                        desk.main(
                            ["switch", "p/cl", "--to", "local-gpu", "--note", "Carry on"]
                        ),
                        0,
                    )
                self.assertIn("p/cl now runs in local-gpu", out_sw.getvalue())
                self.assertEqual(started, [("p/cl", ["--permission-mode", "plan"])])

                # 5) Switch local-gpu (empty) -> codex switches directly with no handoff.
                started.clear()
                out_back = io.StringIO()
                with (
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    contextlib.redirect_stdout(out_back),
                ):
                    self.assertEqual(
                        desk.main(["switch", "p/cl", "--to", "codex", "--carry-on"]), 0
                    )
                self.assertIn("p/cl now runs in codex", out_back.getvalue())
                self.assertIn("switched directly, no handoff needed", out_back.getvalue())
                self.assertEqual(started, [("p/cl", None)])

    def test_unlisted_skips_bare_tmp_and_tmp_subdirs(self):
        agents = {
            "aaa11111": {"kind": "interactive", "pid": os.getpid(), "cwd": "/tmp", "name": "tmp-aa", "status": "idle"},
            "bbb22222": {"kind": "interactive", "pid": os.getpid(), "cwd": "/tmp/desk-usage-probe", "name": "probe", "status": "idle"},
            "ccc33333": {"kind": "interactive", "pid": os.getpid(), "cwd": "/work/app", "name": "real-tab", "status": "idle"},
        }
        with (
            mock.patch.dict(os.environ, {}, clear=False),
            mock.patch.object(desk, "panes_by_tty", return_value={}),
            mock.patch.object(desk, "transcript_of", return_value=None),
        ):
            os.environ.pop("DESK_TABS_UNDER", None)
            rows = desk.unlisted({}, agents, {"app": "/work/app"})
        self.assertEqual([r["id"] for r in rows], ["ccc33333"])

    def test_desk_chats_lists_and_adopts_across_claude_agy_and_codex(self):
        import sqlite3

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj_dir = root / "webapp"
            proj_dir.mkdir()
            desk_home = root / "desk-state"
            desk_home.mkdir()
            (desk_home / "projects.json").write_text(json.dumps({"webapp": str(proj_dir)}))
            (desk_home / "streams.json").write_text(json.dumps({}))

            # 1) Saved Claude transcript
            claude_proj = root / ".claude" / "projects" / desk.stored_as(str(proj_dir))
            claude_proj.mkdir(parents=True)
            claude_id = "11111111-1111-1111-1111-111111111111"
            (claude_proj / f"{claude_id}.jsonl").write_text(
                "\n".join(
                    [
                        json.dumps({"type": "user", "cwd": str(proj_dir), "message": {"content": "Fix auth flow in webapp " + ("x" * 240)}}),
                        json.dumps({"type": "ai-title", "aiTitle": "Auth Flow Fix", "sessionId": claude_id}),
                    ]
                )
                + "\n"
            )

            # 2) Saved agy conversation in conversation_summaries.db + brain dir
            agy_dir = root / "agy-home"
            agy_id = "22222222-2222-2222-2222-222222222222"
            (agy_dir / "brain" / agy_id).mkdir(parents=True)
            (agy_dir / "brain" / "33333333-3333-3333-3333-333333333333").mkdir(parents=True)
            conn = sqlite3.connect(agy_dir / "conversation_summaries.db")
            conn.execute(
                "CREATE TABLE conversation_summaries ("
                "conversation_id text, title text, preview text, step_count int, "
                "last_modified_time text, workspace_uris text, status text, "
                "parent_conversation_id text, nesting_depth int)"
            )
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?,?,?,?)",
                (
                    agy_id,
                    "Sidebar Polish",
                    "Make sidebar clean",
                    12,
                    "2026-12-05 19:00:00+00:00",
                    json.dumps([f"file://{proj_dir}"]),
                    "CASCADE_RUN_STATUS_IDLE",
                    "",
                    0,
                ),
            )
            # One-shot headless probe (no title, step_count=2) must be excluded.
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?,?,?,?)",
                (
                    "33333333-3333-3333-3333-333333333333",
                    "",
                    "headless prompt",
                    2,
                    "2026-12-05 19:05:00+00:00",
                    json.dumps([f"file://{proj_dir}"]),
                    "CASCADE_RUN_STATUS_IDLE",
                    "",
                    0,
                ),
            )
            conn.commit()
            conn.close()

            # 3) Saved Codex rollout
            codex_dir = root / "codex-home" / "sessions" / "2026" / "12" / "05"
            codex_dir.mkdir(parents=True)
            codex_id = "44444444-4444-4444-4444-444444444444"
            (codex_dir / f"rollout-2026-12-05T18-00-00-{codex_id}.jsonl").write_text(
                "\n".join(
                    [
                        json.dumps({"type": "session_meta", "payload": {"id": codex_id, "cwd": str(proj_dir), "timestamp": "2026-12-05T18:00:00Z"}}),
                        json.dumps({"type": "response_item", "payload": {"role": "user", "content": [{"text": "Refactor billing worker"}]}}),
                    ]
                )
                + "\n"
            )

            started = []
            env = {
                "DESK_HOME": str(desk_home),
                "DESK_AGY_HOME": str(agy_dir),
                "CODEX_HOME": str(root / "codex-home"),
                "HOME": str(root),
            }
            with (
                mock.patch.dict(os.environ, env, clear=False),
                mock.patch.object(desk, "claude_agents", return_value={}),
                mock.patch.object(desk, "open_sessions", return_value={}),
                mock.patch.object(desk, "start", side_effect=lambda entry, resume=False, **kw: started.append((entry["id"], desk.harness_of(entry), desk.conversation_of(entry), resume))),
            ):
                out = io.StringIO()
                with contextlib.redirect_stdout(out):
                    self.assertEqual(desk.main(["chats", "webapp", "--json"]), 0)
                listed = json.loads(out.getvalue())
                self.assertEqual(
                    {(c["id"], c["agent"]) for c in listed},
                    {(claude_id, "claude"), (agy_id, "agy"), (codex_id, "codex")},
                )

                # Adopt agy chat with auto-derived stream name
                self.assertEqual(desk.main(["adopt", agy_id[:8], "webapp", "--agent", "agy"]), 0)
                # Adopt codex chat with explicit stream name
                self.assertEqual(desk.main(["adopt", codex_id[:8], "webapp", "billing", "--agent", "codex"]), 0)
                # Adopt claude chat by prefix
                self.assertEqual(desk.main(["adopt", claude_id[:8], "webapp", "auth-fix"]), 0)

            self.assertEqual(
                started,
                [
                    ("webapp/sidebar-polish", "agy", agy_id, True),
                    ("webapp/billing", "codex", codex_id, True),
                    ("webapp/auth-fix", "claude", claude_id, True),
                ],
            )

    def test_desk_new_uses_default_agent_from_user_config(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj_dir = root / "webapp"
            proj_dir.mkdir()
            desk_home = root / "desk-home"
            desk_home.mkdir()
            (desk_home / "projects.json").write_text(json.dumps({"webapp": str(proj_dir)}))
            (desk_home / "config.json").write_text(json.dumps({"default_agent": "agy"}))
            started: list[tuple[str, str]] = []
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(desk_home)}, clear=False),
                mock.patch.object(
                    desk,
                    "start",
                    side_effect=lambda entry, resume=False, **kw: started.append(
                        (entry["id"], desk.harness_of(entry))
                    ),
                ),
            ):
                self.assertEqual(desk.default_harness(), "agy")
                self.assertEqual(desk.main(["new", "webapp", "feat-one"]), 0)

                # Invalid default_agent safely falls back to claude.
                (desk_home / "config.json").write_text(json.dumps({"default_agent": "nonexistent"}))
                self.assertEqual(desk.default_harness(), "claude")
                self.assertEqual(desk.main(["new", "webapp", "feat-two"]), 0)

            self.assertEqual(
                started,
                [("webapp/feat-one", "agy"), ("webapp/feat-two", "claude")],
            )

    def test_agy_find_conversation_filters_by_workspace_ignores_subagents_and_uses_transcript_time(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj_desk = root / "desk"
            proj_other = root / "billing"
            proj_desk.mkdir()
            proj_other.mkdir()
            agy_dir = root / "agy"
            brain = agy_dir / "brain"
            brain.mkdir(parents=True)

            # Create SQLite conversation_summaries.db mirroring real agy schema.
            db = agy_dir / "conversation_summaries.db"
            conn = sqlite3.connect(str(db))
            conn.execute(
                """CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    last_modified_time TEXT,
                    workspace_uris TEXT,
                    status TEXT,
                    parent_conversation_id TEXT,
                    nesting_depth INTEGER
                )"""
            )
            seg_started = desk.epoch("2026-12-05T09:56:00Z")

            def make_conv(cid, ws_dir, created_iso, parent="", depth=0):
                cdir = brain / cid
                log = cdir / ".system_generated" / "logs"
                log.mkdir(parents=True)
                (log / "transcript.jsonl").write_text(
                    json.dumps({"step_index": 0, "created_at": created_iso, "type": "USER_INPUT"}) + "\n"
                )
                conn.execute(
                    "INSERT INTO conversation_summaries VALUES (?, ?, '', ?, ?, '', ?, ?)",
                    (cid, cid, created_iso, json.dumps([f"file://{ws_dir}"]), parent, depth),
                )

            # 1) Earlier conversation from a DIFFERENT project (billing).
            make_conv("other-proj-conv", proj_other, "2026-12-05T09:56:10Z")
            # 2) Subagent conversation in the SAME project (desk), started before the later ctime.
            make_conv("subagent-conv", proj_desk, "2026-12-05T09:56:30Z", parent="real-desk-conv", depth=1)
            # 3) Later top-level conversation in the SAME project.
            make_conv("later-desk-conv", proj_desk, "2026-12-05T10:05:00Z")
            # 4) The REAL desk conversation started first, but whose brain dir gets touched later (higher ctime).
            make_conv("real-desk-conv", proj_desk, "2026-12-05T09:56:50Z")
            # Bump ctime/mtime on real-desk-conv by writing a later artifact file, like real agy does!
            time.sleep(0.02)
            (brain / "real-desk-conv" / "later-artifact.md").write_text("updated hours later\n")
            conn.commit()
            conn.close()

            entry = {
                "id": "desk/help",
                "project": "desk",
                "stream": "help",
                "dir": str(proj_desk),
                "history": [{"agent": "agy", "conversation": None, "started": seg_started, "ended": None, "handoff": None}],
            }
            registry = {"desk/help": entry}
            with mock.patch.dict(os.environ, {"DESK_AGY_HOME": str(agy_dir)}):
                self.assertIsNone(desk.find_conversation(entry, registry))
                registry["desk/later"] = {"history": [desk.segment("agy", "later-desk-conv")]}
                self.assertEqual(desk.find_conversation(entry, registry), "real-desk-conv")

    def test_restore_self_heals_agy_subagent_id_and_restarts_exited_agent_session(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj = root / "billing"
            proj.mkdir()
            state = root / "state"
            state.mkdir()
            agy_dir = root / "agy"
            (agy_dir / "brain" / "parent-conv").mkdir(parents=True)
            (agy_dir / "brain" / "sub-conv").mkdir(parents=True)
            db = agy_dir / "conversation_summaries.db"
            conn = sqlite3.connect(str(db))
            conn.execute(
                """CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    last_modified_time TEXT,
                    workspace_uris TEXT,
                    status TEXT,
                    parent_conversation_id TEXT,
                    nesting_depth INTEGER
                )"""
            )
            conn.execute(
                "INSERT INTO conversation_summaries VALUES ('parent-conv', 'Audit', '', '2026-12-05T19:00:00Z', ?, '', '', 0)",
                (json.dumps([f"file://{proj}"]),),
            )
            conn.execute(
                "INSERT INTO conversation_summaries VALUES ('sub-conv', '', '', '2026-12-04T20:00:00Z', ?, '', 'parent-conv', 1)",
                (json.dumps([f"file://{proj}"]),),
            )
            conn.commit()
            conn.close()

            desk.write_json(
                state / "streams.json",
                {
                    "billing/readiness": {
                        "id": "billing/readiness",
                        "project": "billing",
                        "stream": "readiness",
                        "dir": str(proj),
                        "parked": False,
                        "history": [desk.segment("agy", "sub-conv")],
                    },
                    "billing/crashed": {
                        "id": "billing/crashed",
                        "project": "billing",
                        "stream": "crashed",
                        "dir": str(proj),
                        "parked": False,
                        "history": [desk.segment("claude", "dead-1111")],
                    },
                },
            )
            started: list[tuple[str, str | None, bool]] = []
            killed: list[str] = []
            shell_name = Path(os.environ.get("SHELL") or "/bin/sh").name

            def fake_start(entry, resume, **kw):
                started.append((entry["id"], desk.conversation_of(entry), resume))

            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state), "DESK_AGY_HOME": str(agy_dir)}),
                mock.patch.object(
                    desk,
                    "open_sessions",
                    return_value={"billing/crashed": {"attached": False, "command": shell_name, "pane": "%9"}},
                ),
                mock.patch.object(desk, "kill_session_tree", side_effect=killed.append),
                mock.patch.object(desk, "has_conversation", return_value=True),
                mock.patch.object(desk, "start", side_effect=fake_start),
                mock.patch.object(desk, "tmux", return_value=mock.Mock(stdout="", returncode=0)),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(desk.main(["restore"]), 0)

            self.assertEqual(killed, ["billing/crashed"])
            self.assertIn(("billing/readiness", "parent-conv", True), started)
            self.assertIn(("billing/crashed", "dead-1111", True), started)
            saved = desk.read_json(state / "streams.json")
            self.assertEqual(desk.conversation_of(saved["billing/readiness"]), "parent-conv")

    def test_claude_stream_at_trust_prompt_reports_needs_you_trust_instead_of_stopped(self):
        entry = {
            "id": "home/claude-config",
            "project": "home",
            "stream": "claude-config",
            "dir": "/work/home",
            "history": [desk.segment("claude", "36ce2613-886e-4371-be02-814d25b3959c")],
        }
        sessions = {
            "home/claude-config": {
                "attached": False,
                "command": "claude",
                "pane": "%15",
                "screen": "Quick safety check: Is this a project you created or one you trust?\n❯ No, exit\n  Yes, I trust this folder\n",
            }
        }
        self.assertEqual(desk.state_of(entry, sessions, {}), ("needs you: trust", ""))

    def test_capture_screens_escapes_percent_in_pane_ids_for_tmux_strftime(self):
        seen_args: list[tuple[str, ...]] = []

        def fake_tmux(*args, check=True):
            seen_args.append(args)
            # Extract the sentinel from the display-message arg and echo it back with `%%` unescaped like tmux does.
            fmt = args[2]
            self.assertIn("%%13", fmt)
            unescaped = fmt.replace("%%", "%")
            return mock.Mock(returncode=0, stdout=f"{unescaped}\nQuick safety check\n")

        with mock.patch.object(desk, "tmux", side_effect=fake_tmux):
            screens = desk.capture_screens(["%13"])
        self.assertEqual(screens, {"%13": "Quick safety check"})

    def test_unlisted_and_move_detect_custom_claude_like_harness_from_process_env(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            proj = root / "webapp"
            state.mkdir()
            proj.mkdir()
            desk.write_json(
                state / "config.json",
                {
                    "harnesses": {
                        "local-gpu": {
                            "binary": "claude-local",
                            "claude_like": True,
                            "exclusive_slot": "gpu",
                            "health_url": "http://127.0.0.1:8081/health",
                            "label": "Local GPU",
                        }
                    }
                },
            )
            agents = {
                "11111111-1111-1111-1111-111111111111": {
                    "kind": "interactive",
                    "status": "idle",
                    "cwd": str(proj),
                    "pid": 4242,
                    "name": "gpu-tab",
                },
                "22222222-2222-2222-2222-222222222222": {
                    "kind": "interactive",
                    "status": "idle",
                    "cwd": str(proj),
                    "pid": 4343,
                    "name": "cloud-tab",
                },
            }

            def fake_env(pid):
                if pid == 4242:
                    return {"ANTHROPIC_BASE_URL": "http://localhost:8081"}
                return {}

            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "is_alive", return_value=True),
                mock.patch.object(desk, "panes_by_tty", return_value={}),
                mock.patch.object(desk, "transcript_of", return_value=None),
                mock.patch.object(desk, "process_env", side_effect=fake_env),
            ):
                rows = desk.unlisted({}, agents, {"webapp": str(proj)})
            by_name = {r["name"]: r["agent"] for r in rows}
            self.assertEqual(by_name, {"gpu-tab": "local-gpu", "cloud-tab": "claude"})

            # Explicit DESK_HARNESS env var also identifies a custom claude_like harness; unknown values fall back.
            with mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False):
                with mock.patch.object(desk, "process_env", return_value={"DESK_HARNESS": "local-gpu"}):
                    self.assertEqual(desk.detect_claude_harness(9999), "local-gpu")
                with mock.patch.object(desk, "process_env", return_value={"DESK_HARNESS": "unknown"}):
                    self.assertEqual(desk.detect_claude_harness(9999), "claude")

            # Moving an outside custom-harness tab into Desk preserves its detected harness!
            desk.write_json(state / "projects.json", {"webapp": str(proj)})
            adopted: list[tuple[str, str]] = []
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "outside_desk", return_value=("11111111-1111-1111-1111-111111111111", agents["11111111-1111-1111-1111-111111111111"])),
                mock.patch.object(desk, "has_conversation", return_value=True),
                mock.patch.object(desk, "conversation_folder", return_value=str(proj)),
                mock.patch.object(desk, "open_sessions", return_value={}),
                mock.patch.object(desk, "process_env", side_effect=fake_env),
                mock.patch.object(desk, "still_running", return_value=False),
                mock.patch.object(os, "kill"),
                mock.patch.object(desk, "adopt", side_effect=lambda key, sid, _f, _p, _r, agent="claude": adopted.append((key, agent))),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(desk.main(["move", "gpu-tab", "webapp", "gpu-stream"]), 0)
            self.assertEqual(adopted, [("webapp/gpu-stream", "local-gpu")])

            # Safety gates before SIGTERM: active GPU holder, missing folder, and busy without --now must refuse without killing.
            desk.write_json(
                state / "streams.json",
                {
                    "webapp/other-gpu": {
                        "id": "webapp/other-gpu",
                        "project": "webapp",
                        "stream": "other-gpu",
                        "dir": str(proj),
                        "parked": False,
                        "history": [desk.segment("local-gpu", "33333333-3333-3333-3333-333333333333")],
                    }
                },
            )
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "outside_desk", return_value=("11111111-1111-1111-1111-111111111111", agents["11111111-1111-1111-1111-111111111111"])),
                mock.patch.object(desk, "has_conversation", return_value=True),
                mock.patch.object(desk, "conversation_folder", return_value=str(proj)),
                mock.patch.object(desk, "open_sessions", return_value={"webapp/other-gpu": {"attached": False, "command": "claude-local", "pane": "%9"}}),
                mock.patch.object(desk, "process_env", side_effect=fake_env),
                mock.patch.object(os, "kill") as kill_mock,
                contextlib.redirect_stderr(io.StringIO()) as err,
            ):
                self.assertNotEqual(desk.main(["move", "gpu-tab", "webapp", "gpu-stream"]), 0)
                self.assertIn("exclusive", err.getvalue())
                kill_mock.assert_not_called()

            busy_row = dict(agents["22222222-2222-2222-2222-222222222222"], status="busy")
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "outside_desk", return_value=("22222222-2222-2222-2222-222222222222", busy_row)),
                mock.patch.object(desk, "has_conversation", return_value=True),
                mock.patch.object(desk, "conversation_folder", return_value=str(proj)),
                mock.patch.object(desk, "transcript_of", return_value=None),
                mock.patch.object(desk, "open_sessions", return_value={}),
                mock.patch.object(desk, "process_env", return_value={}),
                mock.patch.object(os, "kill") as kill_mock,
                contextlib.redirect_stderr(io.StringIO()) as err,
            ):
                self.assertNotEqual(desk.main(["move", "cloud-tab", "webapp", "busy-stream"]), 0)
                self.assertIn("--now", err.getvalue())
                kill_mock.assert_not_called()

            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "outside_desk", return_value=("22222222-2222-2222-2222-222222222222", busy_row)),
                mock.patch.object(desk, "has_conversation", return_value=True),
                mock.patch.object(desk, "conversation_folder", return_value=str(root / "missing-dir")),
                mock.patch.object(desk, "open_sessions", return_value={}),
                mock.patch.object(desk, "process_env", return_value={}),
                mock.patch.object(os, "kill") as kill_mock,
                contextlib.redirect_stderr(io.StringIO()) as err,
            ):
                self.assertNotEqual(desk.main(["move", "cloud-tab", "webapp", "busy-stream", "--now"]), 0)
                self.assertIn("not a folder", err.getvalue())
                kill_mock.assert_not_called()

            # Passing --now on a genuinely busy tab proceeds with SIGTERM and adopts it.
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "outside_desk", return_value=("22222222-2222-2222-2222-222222222222", busy_row)),
                mock.patch.object(desk, "has_conversation", return_value=True),
                mock.patch.object(desk, "conversation_folder", return_value=str(proj)),
                mock.patch.object(desk, "transcript_of", return_value=None),
                mock.patch.object(desk, "open_sessions", return_value={}),
                mock.patch.object(desk, "process_env", return_value={}),
                mock.patch.object(desk, "still_running", return_value=False),
                mock.patch.object(os, "kill") as kill_mock,
                mock.patch.object(desk, "adopt"),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(desk.main(["move", "cloud-tab", "webapp", "busy-stream", "--now"]), 0)
                kill_mock.assert_called_once_with(4343, signal.SIGTERM)

    def test_claude_busy_with_completed_turn_in_transcript_is_idle_and_movable(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj = root / "webapp"
            proj.mkdir()
            tr = root / "session.jsonl"
            tr.write_text(
                "\n".join(
                    [
                        json.dumps({"type": "assistant", "timestamp": "2026-12-05T10:00:00Z", "message": {"stop_reason": "end_turn"}}),
                        json.dumps({"type": "system", "subtype": "turn_duration", "timestamp": "2026-12-05T10:00:01Z"}),
                        json.dumps({"type": "system", "subtype": "away_summary", "timestamp": "2026-12-05T10:05:00Z"}),
                        json.dumps({"type": "bridge-session"}),
                    ]
                )
                + "\n"
            )
            agents = {
                "aaaa1111-1111-1111-1111-111111111111": {
                    "kind": "interactive",
                    "status": "busy",
                    "cwd": str(proj),
                    "pid": 5151,
                    "name": "bg-server-tab",
                }
            }
            with (
                mock.patch.object(desk, "is_alive", return_value=True),
                mock.patch.object(desk, "panes_by_tty", return_value={}),
                mock.patch.object(desk, "transcript_of", return_value=str(tr)),
                mock.patch.object(desk, "process_env", return_value={}),
            ):
                rows = desk.unlisted({}, agents, {"webapp": str(proj)})
            self.assertEqual(rows[0]["state"], "idle")

            # Negative case 1: a trailing user prompt after turn_duration means a new turn is active -> stays busy.
            tr_active = root / "active.jsonl"
            tr_active.write_text(
                "\n".join(
                    [
                        json.dumps({"type": "system", "subtype": "turn_duration", "timestamp": "2026-12-05T10:00:01Z"}),
                        json.dumps({"type": "user", "timestamp": "2026-12-05T10:01:00Z"}),
                    ]
                )
                + "\n"
            )
            with mock.patch.object(desk, "transcript_of", return_value=str(tr_active)):
                self.assertEqual(
                    desk._claude_effective_status("aaaa1111-1111-1111-1111-111111111111", {"status": "busy"}),
                    "busy",
                )

            # Negative case 2: a turn_duration less than 2 seconds old stays busy during the grace window.
            tr_recent = root / "recent.jsonl"
            now_iso = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
            tr_recent.write_text(
                json.dumps({"type": "system", "subtype": "turn_duration", "timestamp": now_iso}) + "\n"
            )
            with (
                mock.patch.object(desk, "transcript_of", return_value=str(tr_recent)),
                mock.patch.object(desk.time, "time", return_value=desk.epoch(now_iso) + 0.5),
            ):
                self.assertEqual(
                    desk._claude_effective_status("aaaa1111-1111-1111-1111-111111111111", {"status": "busy"}),
                    "busy",
                )

    def test_claude_idle_compaction_and_interrupt_without_mid_turn_flapping(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            # 1) Compaction + >100 KB of attachments + frame-link + informational/pr-link/
            # queue-operation/local-command housekeeping appended AFTER turn_duration must
            # expand past the 16 KB fast-path and read idle.
            tr = root / "compacted.jsonl"
            big_payload = "x" * 60_000
            tr.write_text(
                "\n".join(
                    [
                        json.dumps({"type": "assistant", "timestamp": "2026-12-05T10:00:00Z", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}),
                        json.dumps({"type": "system", "subtype": "turn_duration", "timestamp": "2026-12-05T10:00:01Z"}),
                        json.dumps({"type": "system", "subtype": "compact_boundary", "timestamp": "2026-12-05T11:00:00Z"}),
                        json.dumps({"type": "user", "isCompactSummary": True, "timestamp": "2026-12-05T11:00:00Z", "message": {"content": "This session is being continued"}}),
                        json.dumps({"type": "attachment", "timestamp": "2026-12-05T11:00:01Z", "attachment": {"type": "skill_listing", "data": big_payload}}),
                        json.dumps({"type": "attachment", "timestamp": "2026-12-05T11:00:01Z", "attachment": {"type": "deferred_tools_delta", "data": big_payload}}),
                        json.dumps({"type": "system", "subtype": "informational", "timestamp": "2026-12-05T11:00:02Z"}),
                        json.dumps({"type": "frame-link", "timestamp": "2026-12-05T11:00:02Z"}),
                        json.dumps({"type": "pr-link", "timestamp": "2026-12-05T11:00:03Z"}),
                        json.dumps({"type": "queue-operation", "operation": "enqueue", "timestamp": "2026-12-05T11:00:04Z"}),
                        json.dumps({"type": "user", "isMeta": True, "timestamp": "2026-12-05T11:00:05Z", "message": {"role": "user", "content": "<local-command-caveat>...</local-command-caveat>"}}),
                        json.dumps({"type": "user", "timestamp": "2026-12-05T11:00:05Z", "message": {"role": "user", "content": "<command-name>/model</command-name>"}}),
                        json.dumps({"type": "user", "timestamp": "2026-12-05T11:00:05Z", "message": {"role": "user", "content": "<local-command-stdout>Set model</local-command-stdout>"}}),
                        json.dumps({"type": "bridge-session"}),
                    ]
                )
                + "\n"
            )
            with mock.patch.object(desk, "transcript_of", return_value=str(tr)):
                self.assertEqual(desk._claude_effective_status("sid-compact", {"status": "busy"}), "idle")

            # 2) Long active LLM/tool wait (`api-request` + trailing `frame-link` 24s ago) MUST
            # stay busy rather than demoting on age.
            tr_working = root / "working.jsonl"
            tr_working.write_text(
                "\n".join(
                    [
                        json.dumps({"type": "user", "timestamp": "2026-12-05T10:00:00Z", "message": {"content": "build the layout"}}),
                        json.dumps({"type": "api-request", "timestamp": "2026-12-05T10:00:01Z"}),
                        json.dumps({"type": "frame-link", "timestamp": "2026-12-05T10:00:02Z"}),
                    ]
                )
                + "\n"
            )
            with (
                mock.patch.object(desk, "transcript_of", return_value=str(tr_working)),
                mock.patch.object(desk.time, "time", return_value=desk.epoch("2026-12-05T10:00:25Z")),
            ):
                self.assertEqual(desk._claude_effective_status("sid-work", {"status": "busy"}), "busy")

            # 3) Cross-session message (`isMeta: true` user record after old turn_duration) starts
            # a real turn and MUST stay busy (never walk past it to the old turn_duration).
            tr_cross = root / "cross-session.jsonl"
            tr_cross.write_text(
                "\n".join(
                    [
                        json.dumps({"type": "system", "subtype": "turn_duration", "timestamp": "2026-12-05T10:00:01Z"}),
                        json.dumps({"type": "queue-operation", "operation": "enqueue", "timestamp": "2026-12-05T10:01:00Z"}),
                        json.dumps({"type": "pr-link", "timestamp": "2026-12-05T10:01:01Z"}),
                        json.dumps({"type": "user", "isMeta": True, "timestamp": "2026-12-05T10:01:02Z", "message": {"role": "user", "content": "Another Claude session sent a message:\n<agent-message>check this</agent-message>"}}),
                    ]
                )
                + "\n"
            )
            with (
                mock.patch.object(desk, "transcript_of", return_value=str(tr_cross)),
                mock.patch.object(desk.time, "time", return_value=desk.epoch("2026-12-05T10:01:15Z")),
            ):
                self.assertEqual(desk._claude_effective_status("sid-cross", {"status": "busy"}), "busy")

            # 4) Thinking block stamped with `stop_reason: "end_turn"` 12s before text/turn_duration
            # MUST stay busy.
            tr_thinking = root / "thinking-end-turn.jsonl"
            tr_thinking.write_text(
                "\n".join(
                    [
                        json.dumps({"type": "user", "timestamp": "2026-12-05T10:00:00Z", "message": {"content": "review this"}}),
                        json.dumps({"type": "assistant", "timestamp": "2026-12-05T10:01:00Z", "message": {"stop_reason": "end_turn", "content": [{"type": "thinking", "thinking": "..."}]}}),
                    ]
                )
                + "\n"
            )
            with (
                mock.patch.object(desk, "transcript_of", return_value=str(tr_thinking)),
                mock.patch.object(desk.time, "time", return_value=desk.epoch("2026-12-05T10:01:12Z")),
            ):
                self.assertEqual(desk._claude_effective_status("sid-think", {"status": "busy"}), "busy")

            # 5) `stop_hook_summary` that injected a directive or hook error continues the turn
            # and MUST stay busy; a clean `stop_hook_summary` with no errors/context reads idle.
            for idx, extra in enumerate(
                [
                    {"hookErrors": ["directive: keep going"], "hookAdditionalContext": [], "preventedContinuation": False},
                    {"hookErrors": [], "hookAdditionalContext": ["directive: second step"], "preventedContinuation": False},
                    {"hookErrors": [], "hookAdditionalContext": [], "preventedContinuation": True},
                ]
            ):
                tr_cont = root / f"stop-hook-cont-{idx}.jsonl"
                tr_cont.write_text(
                    json.dumps({"type": "system", "subtype": "stop_hook_summary", "timestamp": "2026-12-05T10:00:00Z", **extra})
                    + "\n"
                )
                with (
                    mock.patch.object(desk, "transcript_of", return_value=str(tr_cont)),
                    mock.patch.object(desk.time, "time", return_value=desk.epoch("2026-12-05T10:00:10Z")),
                ):
                    self.assertEqual(desk._claude_effective_status(f"sid-cont-{idx}", {"status": "busy"}), "busy")

            tr_clean_stop = root / "stop-hook-clean.jsonl"
            tr_clean_stop.write_text(
                json.dumps(
                    {
                        "type": "system",
                        "subtype": "stop_hook_summary",
                        "timestamp": "2026-12-05T10:00:00Z",
                        "hookErrors": [],
                        "hookAdditionalContext": [],
                        "preventedContinuation": False,
                        "hasOutput": True,
                    }
                )
                + "\n"
            )
            with (
                mock.patch.object(desk, "transcript_of", return_value=str(tr_clean_stop)),
                mock.patch.object(desk.time, "time", return_value=desk.epoch("2026-12-05T10:00:10Z")),
            ):
                self.assertEqual(desk._claude_effective_status("sid-clean-stop", {"status": "busy"}), "idle")

            # 6) Esc-interrupted turn with a background shell: exact `[Request interrupted by user...]`
            # >= 2s ago reads idle, while a user prompt merely quoting that text stays busy.
            tr_esc = root / "esc-interrupted.jsonl"
            tr_esc.write_text(
                "\n".join(
                    [
                        json.dumps({"type": "user", "timestamp": "2026-12-05T10:00:00Z", "message": {"content": "run server"}}),
                        json.dumps({"type": "user", "timestamp": "2026-12-05T10:00:10Z", "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}}),
                    ]
                )
                + "\n"
            )
            with (
                mock.patch.object(desk, "transcript_of", return_value=str(tr_esc)),
                mock.patch.object(desk.time, "time", return_value=desk.epoch("2026-12-05T10:00:15Z")),
            ):
                self.assertEqual(desk._claude_effective_status("sid-esc", {"status": "busy"}), "idle")

            tr_quoted = root / "quoted-interrupt.jsonl"
            tr_quoted.write_text(
                json.dumps({"type": "user", "timestamp": "2026-12-05T10:00:00Z", "message": {"role": "user", "content": "Why did I see [Request interrupted by user] earlier?"}})
                + "\n"
            )
            with (
                mock.patch.object(desk, "transcript_of", return_value=str(tr_quoted)),
                mock.patch.object(desk.time, "time", return_value=desk.epoch("2026-12-05T10:00:15Z")),
            ):
                self.assertEqual(desk._claude_effective_status("sid-quote", {"status": "busy"}), "busy")

    def test_restore_does_not_kill_exited_pane_when_local_server_offline_and_persists_aoe_id(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj = root / "webapp"
            state = root / "state"
            proj.mkdir()
            state.mkdir()
            desk.write_json(
                state / "config.json",
                {
                    "harnesses": {
                        "local-gpu": {
                            "binary": "claude-local",
                            "claude_like": True,
                            "exclusive_slot": "gpu",
                            "health_url": "http://127.0.0.1:8081/health",
                        }
                    }
                },
            )
            desk.write_json(
                state / "streams.json",
                {
                    "webapp/gpu": {
                        "id": "webapp/gpu",
                        "project": "webapp",
                        "stream": "gpu",
                        "dir": str(proj),
                        "parked": False,
                        "history": [desk.segment("local-gpu", "11111111-1111-1111-1111-111111111111")],
                    },
                    "webapp/aoe-s": {
                        "id": "webapp/aoe-s",
                        "project": "webapp",
                        "stream": "aoe-s",
                        "dir": str(proj),
                        "runner": "aoe",
                        "parked": False,
                        "history": [desk.segment("claude", "22222222-2222-2222-2222-222222222222")],
                    },
                },
            )
            killed: list[str] = []
            shell_name = Path(os.environ.get("SHELL") or "/bin/sh").name

            def fake_start(entry, resume, **kw):
                if entry.get("runner") == "aoe":
                    entry["aoe"] = "aoe-new-id-99"

            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(
                    desk,
                    "open_sessions",
                    return_value={"webapp/gpu": {"attached": False, "command": shell_name, "pane": "%5"}},
                ),
                mock.patch.object(desk, "probe_harness_health", return_value={"online": False}),
                mock.patch.object(desk, "kill_session_tree", side_effect=killed.append),
                mock.patch.object(desk, "start", side_effect=fake_start),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(desk.main(["restore"]), 1)
            self.assertEqual(killed, [], "exited GPU session must not be killed when skipped offline")
            saved = desk.read_json(state / "streams.json")
            self.assertEqual(saved["webapp/aoe-s"].get("aoe"), "aoe-new-id-99")

    def test_project_remove_unregisters_safely_and_cleans_metadata(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            alpha = root / "alpha"
            beta = root / "beta"
            state.mkdir()
            alpha.mkdir()
            beta.mkdir()
            sentinel = alpha / "keep-me.txt"
            sentinel.write_text("important")

            desk.write_json(state / "projects.json", {"alpha": str(alpha), "beta": str(beta)})
            desk.write_json(state / "runners.json", {"alpha": "aoe", "beta": "tmux"})
            desk.write_json(
                state / "config.json",
                {
                    "project_colors": {"alpha": "mint", "beta": "rose"},
                    "project_order": ["beta", "alpha"],
                },
            )
            desk.write_json(
                state / "streams.json",
                {
                    "alpha/parked-one": {
                        "id": "alpha/parked-one",
                        "project": "alpha",
                        "stream": "parked-one",
                        "dir": str(alpha),
                        "parked": True,
                        "history": [desk.segment("claude", "11111111-1111-1111-1111-111111111111")],
                    }
                },
            )

            with mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False):
                # Refuses missing name, conflicting args, unknown project, and projects with streams.
                with contextlib.redirect_stderr(io.StringIO()) as err:
                    self.assertNotEqual(desk.main(["project", "--remove"]), 0)
                    self.assertIn("usage:", err.getvalue())
                with contextlib.redirect_stderr(io.StringIO()) as err:
                    self.assertNotEqual(desk.main(["project", "alpha", str(alpha), "--remove"]), 0)
                    self.assertIn("cannot be combined", err.getvalue())
                with contextlib.redirect_stderr(io.StringIO()) as err:
                    self.assertNotEqual(desk.main(["project", "ghost", "--remove"]), 0)
                    self.assertIn("no project", err.getvalue())
                with contextlib.redirect_stderr(io.StringIO()) as err:
                    self.assertNotEqual(desk.main(["project", "alpha", "--remove"]), 0)
                    self.assertIn("still has streams", err.getvalue())
                self.assertIn("alpha", desk.read_json(state / "projects.json"))

                # Once alpha has no streams, --remove unregisters it and cleans runners + config, leaving disk untouched.
                desk.write_json(state / "streams.json", {})
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    self.assertEqual(desk.main(["project", "alpha", "--remove"]), 0)
                    self.assertIn("removed project alpha", out.getvalue())

            self.assertEqual(desk.read_json(state / "projects.json"), {"beta": str(beta)})
            self.assertEqual(desk.read_json(state / "runners.json"), {"beta": "tmux"})
            cfg = desk.read_json(state / "config.json")
            self.assertEqual(cfg.get("project_colors"), {"beta": "rose"})
            self.assertEqual(cfg.get("project_order"), ["beta"])
            self.assertTrue(sentinel.exists(), "files on disk must never be deleted")

    def test_project_order_controls_project_listing_and_stream_numbers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            state.mkdir()
            for p in ("alpha", "beta", "gamma"):
                (root / p).mkdir()
            desk.write_json(
                state / "projects.json",
                {p: str(root / p) for p in ("alpha", "beta", "gamma")},
            )
            registry = {
                "alpha/first": {"project": "alpha", "stream": "first", "created": 10},
                "gamma/second": {"project": "gamma", "stream": "second", "created": 20},
                "beta/third": {"project": "beta", "stream": "third", "created": 30},
                "gamma/fourth": {"project": "gamma", "stream": "fourth", "created": 40},
            }
            with mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False):
                # Without project_order: creation time order.
                self.assertEqual(
                    desk.numbers(registry),
                    {"alpha/first": 1, "gamma/second": 2, "beta/third": 3, "gamma/fourth": 4},
                )
                # With project_order ["gamma", "beta"]: gamma streams come first (in creation order), then beta, then alpha.
                desk.write_json(state / "config.json", {"project_order": ["gamma", "beta"]})
                self.assertEqual(
                    desk.numbers(registry),
                    {"gamma/second": 1, "gamma/fourth": 2, "beta/third": 3, "alpha/first": 4},
                )
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    self.assertEqual(desk.main(["project"]), 0)
                listed = [line.split()[0] for line in out.getvalue().strip().splitlines()]
                self.assertEqual(listed, ["gamma", "beta", "alpha"])

    def test_update_check_cache_opt_out_and_install_kind_detection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            state.mkdir()

            # Install kind detection + Homebrew Cellar version fallback
            brew_dir = root / "opt" / "homebrew" / "Cellar" / "agent-desk" / "0.1.3" / "libexec"
            brew_dir.mkdir(parents=True)
            self.assertEqual(desk.detect_install_kind(brew_dir), "homebrew")
            self.assertEqual(desk.desk_version(brew_dir), "0.1.3")

            git_dir = root / "src-clone"
            (git_dir / ".git").mkdir(parents=True)
            self.assertEqual(desk.detect_install_kind(git_dir), "git")

            tar_dir = root / "share-install"
            tar_dir.mkdir()
            (tar_dir / "VERSION").write_text("0.1.0\n")
            self.assertEqual(desk.detect_install_kind(tar_dir), "tarball")
            self.assertEqual(desk.desk_version(tar_dir), "0.1.0")

            # Semver comparison
            self.assertTrue(desk.is_newer_version("v0.1.1", "0.1.0"))
            self.assertTrue(desk.is_newer_version("0.2.0", "0.1.9"))
            self.assertFalse(desk.is_newer_version("v0.1.0", "0.1.0"))
            self.assertFalse(desk.is_newer_version("0.0.9", "0.1.0"))
            self.assertFalse(desk.is_newer_version("nightly", "0.1.0"))

            # Cached update check: populates cache once, reuses within 24h without re-fetching.
            fetch_calls = []

            def fake_fetch(slug, timeout=5.0):
                fetch_calls.append(slug)
                return {
                    "tag": "v0.1.2",
                    "version": "0.1.2",
                    "url": f"https://github.com/{slug}/releases/tag/v0.1.2",
                }

            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "fetch_latest_release", side_effect=fake_fetch),
            ):
                os.environ.pop("DESK_NO_UPDATE_CHECK", None)
                first = desk.check_for_update(cached=True, repo=tar_dir)
                self.assertTrue(first["update_available"])
                self.assertEqual(first["latest"], "0.1.2")
                self.assertFalse(first["cached"])
                second = desk.check_for_update(cached=True, repo=tar_dir)
                self.assertTrue(second["update_available"])
                self.assertTrue(second["cached"])
                self.assertEqual(len(fetch_calls), 1, "24h cache must prevent repeated network calls")

            # Opt-out via config.json or DESK_NO_UPDATE_CHECK=1 makes zero network calls.
            # Corrupt or future-dated cache recovers silently without crashing --check --cached.
            (state / "update-check.json").write_text("{corrupt json")
            desk.write_json(state / "config.json", {"update_check": True})
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "fetch_latest_release", side_effect=fake_fetch),
            ):
                os.environ.pop("DESK_NO_UPDATE_CHECK", None)
                recovered = desk.check_for_update(cached=True, repo=tar_dir)
                self.assertTrue(recovered["update_available"])
                self.assertEqual(recovered["latest"], "0.1.2")

            desk.write_json(state / "config.json", {"update_check": False})
            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "fetch_latest_release", side_effect=AssertionError("must not fetch")),
            ):
                res = desk.check_for_update(cached=True, repo=tar_dir)
                self.assertTrue(res.get("disabled"))
                self.assertFalse(res["update_available"])

            desk.write_json(state / "config.json", {"update_check": True})
            with (
                mock.patch.dict(
                    os.environ,
                    {"DESK_HOME": str(state), "DESK_NO_UPDATE_CHECK": "1"},
                    clear=False,
                ),
                mock.patch.object(desk, "fetch_latest_release", side_effect=AssertionError("must not fetch")),
            ):
                res = desk.check_for_update(cached=True, repo=tar_dir)
                self.assertTrue(res.get("disabled"))

    def test_tarball_update_verifies_sha256_blocks_traversal_and_installs_atomically(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            install = root / "agent-desk"
            bin_dir = root / "local-bin"
            state.mkdir()
            (install / "bin").mkdir(parents=True)
            (install / "tmux").mkdir(parents=True)
            bin_dir.mkdir()

            (install / "VERSION").write_text("0.1.0\n")
            (install / "bin" / "desk").write_text("#!/bin/sh\necho old-desk\n")
            (install / "bin" / "desk-ui").write_text("old-ui")
            (install / "tmux" / "desk.conf").write_text("# old conf\n")
            (bin_dir / "desk").symlink_to(install / "bin" / "desk")
            (bin_dir / "desk-ui").symlink_to(install / "bin" / "desk-ui")

            def build_tar(path: Path, entries: dict[str, bytes], bad_symlink: bool = False) -> None:
                with tarfile.open(path, "w:gz") as tf:
                    for name, data in entries.items():
                        info = tarfile.TarInfo(name=name)
                        info.size = len(data)
                        info.mode = 0o755 if "/bin/" in name else 0o644
                        tf.addfile(info, io.BytesIO(data))
                    if bad_symlink:
                        sym = tarfile.TarInfo(name="agent-desk-x86_64-unknown-linux-gnu/bin/evil")
                        sym.type = tarfile.SYMTYPE
                        sym.linkname = "/etc/passwd"
                        tf.addfile(sym)

            target = "x86_64-unknown-linux-gnu"
            asset = f"agent-desk-{target}.tar.gz"

            # 1) Path traversal, absolute path, symlink, and hardlink entries are rejected cleanly.
            bad_tar = root / "bad.tar.gz"
            build_tar(bad_tar, {"agent-desk-x86_64-unknown-linux-gnu/../../pwn": b"x"})
            with self.assertRaises(desk.Refused):
                desk._safe_extract_tarball(bad_tar, root / "out-bad")

            abs_tar = root / "abs.tar.gz"
            build_tar(abs_tar, {"/etc/evil": b"x"})
            with self.assertRaises(desk.Refused):
                desk._safe_extract_tarball(abs_tar, root / "out-abs")

            sym_tar = root / "sym.tar.gz"
            build_tar(sym_tar, {"agent-desk-x86_64-unknown-linux-gnu/VERSION": b"0.1.1\n"}, bad_symlink=True)
            with self.assertRaises(desk.Refused):
                desk._safe_extract_tarball(sym_tar, root / "out-sym")

            hl_tar = root / "hl.tar.gz"
            with tarfile.open(hl_tar, "w:gz") as tf:
                hl = tarfile.TarInfo(name="agent-desk-x86_64-unknown-linux-gnu/bin/hl")
                hl.type = tarfile.LNKTYPE
                hl.linkname = "/etc/passwd"
                tf.addfile(hl)
            with self.assertRaises(desk.Refused):
                desk._safe_extract_tarball(hl_tar, root / "out-hl")

            # 2) Valid release tarball built for v0.1.1 (includes managed `desk-ask`; user's regular file `desk-mcp` is preserved).
            (bin_dir / "desk-mcp").write_text("user custom script")
            good_tar = root / asset
            build_tar(
                good_tar,
                {
                    f"agent-desk-{target}/VERSION": b"0.1.1\n",
                    f"agent-desk-{target}/bin/desk": b"#!/bin/sh\necho new-desk\n",
                    f"agent-desk-{target}/bin/desk-ui": b"new-ui-binary",
                    f"agent-desk-{target}/bin/desk-ask": b"#!/bin/sh\necho ask\n",
                    f"agent-desk-{target}/bin/desk-stop": b"#!/bin/sh\n",
                    f"agent-desk-{target}/bin/desk-agy-hook": b"#!/bin/sh\n",
                    f"agent-desk-{target}/skills/desk/scripts/handoff": b"#!/bin/sh\n",
                    f"agent-desk-{target}/bin/desk-mcp": b"#!/bin/sh\necho mcp\n",
                    f"agent-desk-{target}/tmux/desk.conf": b"# new conf\n",
                    f"agent-desk-{target}/skills/desk/SKILL.md": b"# skill\n",
                },
            )
            tar_bytes = good_tar.read_bytes()
            good_sha = desk.hashlib.sha256(tar_bytes).hexdigest()

            # 2a) Bad SHA256 refuses and leaves old install completely untouched!
            bad_sums = f"{'0' * 64}  {asset}\n".encode()
            with (
                mock.patch.dict(
                    os.environ,
                    {"DESK_HOME": str(state), "AGENT_DESK_BIN_DIR": str(bin_dir)},
                    clear=False,
                ),
                mock.patch.object(desk, "REPO", install),
                mock.patch.object(desk, "platform_target", return_value=target),
                mock.patch.object(
                    desk,
                    "fetch_latest_release",
                    return_value={"tag": "v0.1.1", "version": "0.1.1", "url": "https://example/v0.1.1"},
                ),
                mock.patch.object(
                    desk,
                    "_download_bytes",
                    side_effect=lambda u, **kw: bad_sums if u.endswith("SHA256SUMS") else tar_bytes,
                ),
                contextlib.redirect_stderr(io.StringIO()) as err,
            ):
                self.assertNotEqual(desk.main(["update"]), 0)
                self.assertIn("SHA256 mismatch", err.getvalue())
            self.assertEqual((install / "bin" / "desk-ui").read_text(), "old-ui")
            self.assertEqual(desk.desk_version(install), "0.1.0")

            # 2b) Good SHA256 installs atomically, updates VERSION & symlinks, cleans staging dir!
            good_sums = f"{good_sha}  {asset}\n".encode()
            with (
                mock.patch.dict(
                    os.environ,
                    {"DESK_HOME": str(state), "AGENT_DESK_BIN_DIR": str(bin_dir)},
                    clear=False,
                ),
                mock.patch.object(desk, "REPO", install),
                mock.patch.object(desk, "platform_target", return_value=target),
                mock.patch.object(
                    desk,
                    "fetch_latest_release",
                    return_value={"tag": "v0.1.1", "version": "0.1.1", "url": "https://example/v0.1.1"},
                ),
                mock.patch.object(
                    desk,
                    "_download_bytes",
                    side_effect=lambda u, **kw: good_sums if u.endswith("SHA256SUMS") else tar_bytes,
                ),
                contextlib.redirect_stdout(io.StringIO()) as out,
            ):
                self.assertEqual(desk.main(["update"]), 0)
                self.assertIn("v0.1.0 -> v0.1.1", out.getvalue())

            self.assertEqual(desk.desk_version(install), "0.1.1")
            self.assertEqual((install / "bin" / "desk-ui").read_text(), "new-ui-binary")
            self.assertEqual((install / "tmux" / "desk.conf").read_text(), "# new conf\n")
            self.assertTrue((bin_dir / "desk-ask").is_symlink())
            self.assertFalse((bin_dir / "desk-mcp").is_symlink(), "must not clobber non-symlink user file")
            self.assertEqual((bin_dir / "desk-mcp").read_text(), "user custom script")
            leftovers = [p for p in root.iterdir() if p.name.startswith(".agent-desk-update-")]
            self.assertEqual(leftovers, [], "staging directory must be cleaned up")

            # 2c) Pinned --version on an older tarball without VERSION still writes fallback VERSION and clears cache.
            legacy_tar = root / "legacy.tar.gz"
            build_tar(
                legacy_tar,
                {
                    f"agent-desk-{target}/bin/desk": b"#!/bin/sh\necho v010\n",
                    f"agent-desk-{target}/bin/desk-ui": b"v010-ui",
                    **{f"agent-desk-{target}/{path}": b"legacy" for path in [
                        "bin/desk-mcp", "bin/desk-stop", "bin/desk-agy-hook", "bin/desk-ask",
                        "tmux/desk.conf", "skills/desk/SKILL.md", "skills/desk/scripts/handoff"]},
                },
            )
            legacy_bytes = legacy_tar.read_bytes()
            legacy_sums = f"{desk.hashlib.sha256(legacy_bytes).hexdigest()}  {asset}\n".encode()
            with (
                mock.patch.dict(
                    os.environ,
                    {"DESK_HOME": str(state), "AGENT_DESK_BIN_DIR": str(bin_dir)},
                    clear=False,
                ),
                mock.patch.object(desk, "REPO", install),
                mock.patch.object(desk, "platform_target", return_value=target),
                mock.patch.object(
                    desk,
                    "_download_bytes",
                    side_effect=lambda u, **kw: legacy_sums if u.endswith("SHA256SUMS") else legacy_bytes,
                ),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(desk.main(["update", "--version", "v0.1.0"]), 0)
            self.assertEqual(desk.desk_version(install), "0.1.0")
            self.assertFalse((state / "update-check.json").exists(), "pinned --version must not poison latest cache")

            # 3) Homebrew and dirty git checkouts refuse cleanly; clean git checkout pulls and rebuilds.
            brew_dir = root / "opt" / "homebrew" / "Cellar" / "agent-desk" / "0.1.0" / "libexec"
            brew_dir.mkdir(parents=True)
            with (
                mock.patch.object(desk, "REPO", brew_dir),
                contextlib.redirect_stderr(io.StringIO()) as err,
            ):
                self.assertNotEqual(desk.main(["update"]), 0)
                self.assertIn("brew upgrade agent-desk", err.getvalue())

            git_dir = root / "git-repo"
            (git_dir / ".git").mkdir(parents=True)
            (git_dir / "scripts").mkdir(parents=True)
            build_sh = git_dir / "scripts" / "build-ui.sh"
            build_sh.write_text("#!/bin/sh\nexit 0\n")
            os.chmod(build_sh, 0o755)
            with (
                mock.patch.object(desk, "REPO", git_dir),
                mock.patch.object(
                    subprocess,
                    "run",
                    return_value=mock.Mock(returncode=0, stdout=" M bin/desk\n"),
                ),
                contextlib.redirect_stderr(io.StringIO()) as err,
            ):
                self.assertNotEqual(desk.main(["update"]), 0)
                self.assertIn("uncommitted changes", err.getvalue())

            seen_git_cmds: list[list[str]] = []
            head = "previous"

            def fake_run(cmd, **kw):
                nonlocal head
                seen_git_cmds.append(list(cmd))
                if "symbolic-ref" in cmd:
                    return mock.Mock(returncode=0, stdout="refs/heads/main")
                if "rev-parse" in cmd:
                    return mock.Mock(returncode=0, stdout=head if cmd[-1] == "HEAD" else "target")
                if cmd[0].endswith("/scripts/build-ui.sh"):
                    # A long build must not block stream sends. Publication is exclusive.
                    with (desk.home() / ".lifecycle.lock").open("a+") as lock:
                        desk.fcntl.flock(lock, desk.fcntl.LOCK_SH | desk.fcntl.LOCK_NB)
                    ui = Path(kw["cwd"]) / "bin/desk-ui"
                    ui.parent.mkdir(parents=True)
                    ui.write_text("candidate")
                if "merge" in cmd:
                    self.assertEqual(cmd[-1], "target")
                    head = cmd[-1]
                    with (desk.home() / ".lifecycle.lock").open("a+") as lock, self.assertRaises(BlockingIOError):
                        desk.fcntl.flock(lock, desk.fcntl.LOCK_SH | desk.fcntl.LOCK_NB)
                return mock.Mock(returncode=0, stdout="")

            with (
                mock.patch.object(desk, "REPO", git_dir),
                mock.patch.object(subprocess, "run", side_effect=fake_run),
                contextlib.redirect_stdout(io.StringIO()) as out,
            ):
                self.assertEqual(desk.main(["update"]), 0)
                self.assertIn("updated git checkout", out.getvalue())
            built_at = next(i for i,c in enumerate(seen_git_cmds) if c[0].endswith("/scripts/build-ui.sh"))
            merged_at = next(i for i,c in enumerate(seen_git_cmds) if "merge" in c and "--ff-only" in c)
            self.assertLess(built_at, merged_at)
            self.assertEqual((git_dir / "bin/desk-ui").read_text(), "candidate")

    def test_opencode_like_custom_harness_flags_switch_restore_and_shared_gpu_slot(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj = root / "webapp"
            state = root / "state"
            proj.mkdir()
            state.mkdir()
            desk.write_json(
                state / "config.json",
                {
                    "harnesses": {
                        "local-claude": {
                            "binary": "claude-local",
                            "claude_like": True,
                            "exclusive_slot": "gpu",
                        },
                        "local-oc": {
                            "binary": "opencode-local",
                            "opencode_like": True,
                            "exclusive_slot": "gpu",
                            "label": "Local OC",
                            "tag": "lo",
                        },
                    }
                },
            )
            desk.write_json(
                state / "streams.json",
                {
                    "webapp/oc": {
                        "id": "webapp/oc",
                        "project": "webapp",
                        "stream": "oc",
                        "dir": str(proj),
                        "parked": True,
                        "history": [desk.segment("local-oc", None)],
                    }
                },
            )
            with mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False):
                self.assertEqual(
                    desk.agent_command("local-oc", None, "webapp/oc", False, None, [], prompt="Check auth"),
                    ["opencode-local", "--prompt", "Check auth"],
                )
                self.assertEqual(
                    desk.agent_command("local-oc", None, "webapp/oc", True, None, []),
                    ["opencode-local", "--continue"],
                )
                self.assertEqual(
                    desk.agent_command("local-oc", None, "webapp/oc", False, None, [], yolo=True),
                    ["opencode-local", "--auto"],
                )
                self.assertIn("local-oc", desk.switchable_harnesses())
                self.assertIn("opencode", desk.switchable_harnesses())
                self.assertEqual(desk.gpu_slot_harnesses(), {"local-claude", "local-oc"})

                started: list[tuple[str, bool]] = []
                with (
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    mock.patch.object(desk, "remember_conversation", return_value=None),
                    mock.patch.object(
                        desk,
                        "start",
                        side_effect=lambda entry, resume=False, **kw: started.append((entry["id"], resume)),
                    ),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(desk.main(["restore", "webapp/oc"]), 0)
                self.assertEqual(started, [("webapp/oc", False)])

                # Screen busy/idle detection for opencode and opencode_like harnesses.
                oc_busy = (
                    "  ┃  Build · Local Model\n"
                    "  ╹" + "▀" * 40 + "\n"
                    "   ⬝⬝⬝⬝⬝⬝⬝⬝ esc interrupt      53.5K (20%)  ctrl+p commands\n"
                )
                oc_busy_no_spinner = (
                    "  ┃  Build · Local Model\n"
                    "  ╹" + "▀" * 40 + "\n"
                    "   esc interrupt      53.5K (20%)  ctrl+p commands\n"
                )
                oc_busy_borderless = "   ⬝⬝⬝⬝⬝⬝⬝⬝ esc interrupt\n"
                oc_idle = (
                    "  ┃  Build · Local Model\n"
                    "  ╹" + "▀" * 40 + "\n"
                    "                              53.5K (20%)  ctrl+p commands\n"
                )
                # Prose/draft inside the last 4 non-empty lines strictly above `╹▀▀▀▀` must stay idle.
                oc_prose_quote = (
                    "  ┃  Quoting \"esc interrupt\" and ⬝⬝⬝⬝■■es...upt in draft\n"
                    "  ╹" + "▀" * 40 + "\n"
                    "                              53.5K (20%)  ctrl+p commands\n"
                )
                oc_narrow_ellipsized = (
                    "  ┃  Build · Local Model · high\n"
                    "  ╹" + "▀" * 57 + "\n"
                    "   ⬝⬝⬝⬝■■es...upt  ↓ 1 shell · ◎ goal · 127.2K (49%) · $0.12\n"
                )
                oc_narrow_all_dots = (
                    "  ┃  Build · Local Model · high\n"
                    "  ╹" + "▀" * 57 + "\n"
                    "   ⬝⬝⬝⬝⬝⬝esc...upt  ↓ 1 shell · ◎ goal · 45.1K (17%) · $0.12\n"
                )
                oc_narrow_no_spinner = (
                    "  ┃  Build · Local Model · high\n"
                    "  ╹" + "▀" * 57 + "\n"
                    "   es...upt  ↓ 1 shell · ◎ goal · 45.1K (17%) · $0.12\n"
                )
                oc_narrow_space_ellipsis = (
                    "  ┃  Build · Local Model · high\n"
                    "  ╹" + "▀" * 57 + "\n"
                    "   esc i...upt 45.1K (17%)\n"
                )
                oc_narrow_space_ellipsis2 = (
                    "  ┃  Build · Local Model · high\n"
                    "  ╹" + "▀" * 57 + "\n"
                    "   esc ...upt ↓ 1 shell · 45.1K (17%)\n"
                )
                oc_narrow_unicode_ellipsis = (
                    "  ┃  Build · Local Model · high\n"
                    "  ╹" + "▀" * 57 + "\n"
                    "   esc…upt  45.1K (17%)\n"
                )
                oc_borderless_spinner_ellipsis = (
                    "   ⬝⬝⬝⬝■■es...upt  ↓ 1 shell\n"
                )
                oc_ultra_narrow_spinner = (
                    "  ┃  Build · Local Model\n"
                    "  ╹" + "▀" * 38 + "\n"
                    "   ⬝⬝⬝⬝■■  ↓ 1 shell · 45.1K (17%)\n"
                )
                oc_narrow_idle = (
                    "  ┃  Build · Local Model · high\n"
                    "  ╹" + "▀" * 57 + "\n"
                    "                         ◎ goal · 45.1K (17%) · $0.12\n"
                )
                oc_idle_short_ellipsis = (
                    "  ┃  Build · Local Model\n"
                    "  ╹" + "▀" * 40 + "\n"
                    "   es...t  ◎ goal · 45.1K (17%)\n"
                )
                oc_idle_short_ellipsis2 = (
                    "  ┃  Build · Local Model\n"
                    "  ╹" + "▀" * 40 + "\n"
                    "   e...pt  ◎ goal · 45.1K (17%)\n"
                )
                oc_borderless_prose = (
                    "  The status bar shows \"esc interrupt\" while working.\n"
                    "  Done with task.\n"
                )
                # Exact boundary: 4 non-empty lines below an earlier `╹▀▀▀▀` border must NOT use `below_border`.
                oc_stale_border_scrollback = (
                    "  ╹" + "▀" * 40 + "\n"
                    "  line 1\n"
                    "  ■■■■□□□□ 50%\n"
                    "  quoting \"esc interrupt\" in scrollback\n"
                    "  line 4\n"
                )
                entry_oc = {
                    "id": "webapp/oc",
                    "project": "webapp",
                    "stream": "oc",
                    "dir": str(proj),
                    "history": [desk.segment("local-oc", None)],
                }
                for screen in (
                    oc_busy,
                    oc_busy_no_spinner,
                    oc_busy_borderless,
                    oc_narrow_ellipsized,
                    oc_narrow_all_dots,
                    oc_narrow_no_spinner,
                    oc_narrow_space_ellipsis,
                    oc_narrow_space_ellipsis2,
                    oc_narrow_unicode_ellipsis,
                    oc_borderless_spinner_ellipsis,
                    oc_ultra_narrow_spinner,
                ):
                    self.assertEqual(
                        desk.state_of(entry_oc, {"webapp/oc": {"attached": True, "pane": "%40", "command": "opencode", "screen": screen}}, {}),
                        ("busy", "yes"),
                    )
                for screen in (
                    oc_idle,
                    oc_narrow_idle,
                    oc_idle_short_ellipsis,
                    oc_idle_short_ellipsis2,
                    oc_borderless_prose,
                    oc_stale_border_scrollback,
                    oc_prose_quote,
                ):
                    self.assertEqual(
                        desk.state_of(entry_oc, {"webapp/oc": {"attached": True, "pane": "%40", "command": "opencode", "screen": screen}}, {}),
                        ("idle", "yes"),
                    )

                # Per-process OpenCode CLI config hides tabs + sidebar inside Desk while respecting explicit user overrides.
                self.assertEqual(
                    json.loads(desk._opencode_desk_cli_config(None)),
                    {"tabs": {"mode": "off"}, "session": {"sidebar": "hide"}},
                )
                self.assertEqual(
                    json.loads(desk._opencode_desk_cli_config('{"tabs":{"mode":"on"},"animations":false}')),
                    {"tabs": {"mode": "on"}, "animations": False, "session": {"sidebar": "hide"}},
                )

                # start() injects OPENCODE_CLI_CONFIG_CONTENT for opencode_like streams.
                tmux_calls: list[tuple] = []
                with (
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    mock.patch.object(desk, "kill_grouped_views"),
                    mock.patch.object(
                        desk,
                        "tmux",
                        side_effect=lambda *a, **kw: (tmux_calls.append(a), mock.Mock(stdout="%40\n"))[1],
                    ),
                ):
                    desk.start(entry_oc, resume=False)
                new_sess = next(c for c in tmux_calls if c and c[0] == "new-session")
                self.assertTrue(
                    any(
                        isinstance(arg, str)
                        and arg.startswith("OPENCODE_CLI_CONFIG_CONTENT=")
                        and '"mode":"off"' in arg
                        for arg in new_sess
                    )
                )

    def test_gemini_pi_and_declarative_custom_harness_support(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj = root / "webapp"
            state = root / "state"
            proj.mkdir()
            state.mkdir()
            desk.write_json(
                state / "config.json",
                {
                    "harnesses": {
                        "my-agent": {
                            "binary": "cursor-agent",
                            "prompt_flag": "--message",
                            "resume_args": ["--resume", "{conversation}"],
                            "yolo_args": ["--force"],
                            "busy_pattern": "thinking...|esc to stop",
                            "switchable": True,
                            "env": {"MY_AGENT_MODE": "desk"},
                        }
                    }
                },
            )
            with mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False):
                # Built-in Gemini CLI: UUID session, worktree, -i prompt, --yolo, (esc to cancel, Ns) busy.
                self.assertEqual(
                    desk.agent_command("gemini", "g-1", "webapp/g", False, "feat", [], prompt="Check tests", yolo=True),
                    ["gemini", "--session-id", "g-1", "--worktree", "feat", "--yolo", "-i", "Check tests"],
                )
                self.assertEqual(
                    desk.agent_command("gemini", "g-1", "webapp/g", True, None, []),
                    ["gemini", "--resume", "g-1"],
                )
                self.assertTrue(desk.busy_on_screen("gemini", "⠋ Working (esc to cancel, 12s)\n╭───────╮\n│ >     │\n╰───────╯\n"))
                self.assertFalse(desk.busy_on_screen("gemini", "╭───────╮\n│ >     │\n╰───────╯\n"))

                # Built-in Pi: positional prompt, --continue on resume, Working.../Running... busy.
                self.assertEqual(
                    desk.agent_command("pi", None, "webapp/p", False, None, [], prompt="Fix parser"),
                    ["pi", "Fix parser"],
                )
                self.assertEqual(
                    desk.agent_command("pi", None, "webapp/p", True, None, []),
                    ["pi", "--continue"],
                )
                self.assertTrue(desk.busy_on_screen("pi", "⠋ Working... (esc to interrupt)\n────────\n"))
                self.assertTrue(desk.busy_on_screen("pi", "⠙ Running... (esc to cancel)\n────────\n"))
                self.assertFalse(desk.busy_on_screen("pi", "24%/200k (auto)  claude-sonnet\n"))
                self.assertEqual(desk.read_only_flags("pi"), ["--tools", "read,grep,find,ls"])

                # Declarative custom harness: prompt_flag, resume_args, yolo_args, busy_pattern, switchable, env.
                self.assertIn("my-agent", desk.switchable_harnesses())
                self.assertEqual(
                    desk.agent_command("my-agent", "c-9", "webapp/m", False, None, [], prompt="Review", yolo=True),
                    ["cursor-agent", "--force", "--message", "Review"],
                )
                self.assertEqual(
                    desk.agent_command("my-agent", "c-9", "webapp/m", True, None, []),
                    ["cursor-agent", "--resume", "c-9"],
                )
                # When `{conversation}` is required by resume_args and conversation is None, omit dangling `--resume`.
                self.assertEqual(
                    desk.agent_command("my-agent", None, "webapp/m", True, None, []),
                    ["cursor-agent"],
                )
                self.assertTrue(desk.busy_on_screen("my-agent", "status: esc to stop\n"))
                self.assertFalse(desk.busy_on_screen("my-agent", "ready>\n"))

                # Literal `|`-alternation with regex metacharacters (`(`) works identically to Rust.
                desk.write_json(
                    state / "config.json",
                    {
                        "harnesses": {
                            "my-agent": {
                                "binary": "cursor-agent",
                                "busy_pattern": "Working... (|esc to stop",
                                "env": {"MY_AGENT_MODE": "desk"},
                            },
                            "local-oc": {
                                "binary": "opencode-local",
                                "opencode_like": True,
                            },
                        }
                    },
                )
                self.assertTrue(desk.busy_on_screen("my-agent", "Working... (5s)\n"))
                self.assertTrue(desk.busy_on_screen("my-agent", "esc to stop\n"))
                # Pi 1.8+ top-border spinner (`── ⠦ Working ────`) & selector prompt (`needs you`)
                self.assertTrue(
                    desk.busy_on_screen(
                        "pi",
                        "── ⠦ Working ────────────────────────────────────\n\n─────────────────────────────────────────────────\n~\n39.6%/262k (auto)\n",
                    )
                )
                self.assertFalse(
                    desk.busy_on_screen(
                        "pi",
                        "─────────────────────────────────────────────────\n\n─────────────────────────────────────────────────\n~\n39.6%/262k (auto)\n",
                    )
                )
                self.assertTrue(
                    desk._pi_needs_you_on_screen(
                        "Project trust\n  ↑↓ navigate  enter save  esc cancel\n"
                    )
                )

                # Two opencode_like streams sharing one directory must NOT pass `--continue` on restore
                # (prevents stream A from hijacking stream B's conversation).
                desk.write_json(
                    state / "streams.json",
                    {
                        "webapp/oc-a": {
                            "id": "webapp/oc-a",
                            "project": "webapp",
                            "stream": "oc-a",
                            "dir": str(proj),
                            "parked": True,
                            "history": [desk.segment("local-oc", None)],
                        },
                        "webapp/oc-b": {
                            "id": "webapp/oc-b",
                            "project": "webapp",
                            "stream": "oc-b",
                            "dir": str(proj),
                            "parked": False,
                            "history": [desk.segment("local-oc", None)],
                        },
                    },
                )
                started_shared: list[tuple[str, bool]] = []
                with (
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    mock.patch.object(desk, "remember_conversation", return_value=None),
                    mock.patch.object(
                        desk,
                        "start",
                        side_effect=lambda entry, resume=False, **kw: started_shared.append((entry["id"], resume)),
                    ),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(desk.main(["restore", "webapp/oc-a"]), 0)
                self.assertEqual(started_shared, [("webapp/oc-a", False)])

                entry_custom = {
                    "id": "webapp/m",
                    "project": "webapp",
                    "stream": "m",
                    "dir": str(proj),
                    "history": [desk.segment("my-agent", "c-9")],
                }
                tmux_calls: list[tuple] = []
                with (
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    mock.patch.object(desk, "kill_grouped_views"),
                    mock.patch.object(
                        desk,
                        "tmux",
                        side_effect=lambda *a, **kw: (tmux_calls.append(a), mock.Mock(stdout="%41\n"))[1],
                    ),
                ):
                    desk.start(entry_custom, resume=False)
                new_sess = next(c for c in tmux_calls if c and c[0] == "new-session")
                self.assertIn("MY_AGENT_MODE=desk", new_sess)

                # Gemini restore: session file uses first 8 chars of UUID in filename and
                # stores full `sessionId` inside the JSON. Must resume on exact match, and
                # refuse to resume on prefix collision or missing session file.
                gem_uuid = "f38d582b-02dc-47c7-9999-111122223333"
                other_uuid = "f38d582b-0000-0000-0000-000000000000"
                gem_chats = root / ".gemini" / "tmp" / "projhash" / "chats"
                gem_chats.mkdir(parents=True)
                desk.write_json(
                    state / "streams.json",
                    {
                        "webapp/gem": {
                            "id": "webapp/gem",
                            "project": "webapp",
                            "stream": "gem",
                            "dir": str(proj),
                            "parked": True,
                            "history": [desk.segment("gemini", gem_uuid)],
                        },
                    },
                )
                # 1) Missing session file -> resume=False
                gem_restores: list[tuple[str, bool]] = []
                with (
                    mock.patch.object(Path, "home", return_value=root),
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    mock.patch.object(desk, "remember_conversation", return_value=gem_uuid),
                    mock.patch.object(
                        desk,
                        "start",
                        side_effect=lambda entry, resume=False, **kw: gem_restores.append((entry["id"], resume)),
                    ),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(desk.main(["restore", "webapp/gem"]), 0)
                self.assertEqual(gem_restores[-1], ("webapp/gem", False))

                # 2) Prefix collision (same first 8 hex, different sessionId) -> resume=False
                (gem_chats / "session-2026-11-02T10-36-f38d582b.json").write_text(
                    json.dumps({"sessionId": other_uuid})
                )
                desk.write_json(
                    state / "streams.json",
                    {
                        "webapp/gem": {
                            "id": "webapp/gem",
                            "project": "webapp",
                            "stream": "gem",
                            "dir": str(proj),
                            "parked": True,
                            "history": [desk.segment("gemini", gem_uuid)],
                        },
                    },
                )
                with (
                    mock.patch.object(Path, "home", return_value=root),
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    mock.patch.object(desk, "remember_conversation", return_value=gem_uuid),
                    mock.patch.object(
                        desk,
                        "start",
                        side_effect=lambda entry, resume=False, **kw: gem_restores.append((entry["id"], resume)),
                    ),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(desk.main(["restore", "webapp/gem"]), 0)
                self.assertEqual(gem_restores[-1], ("webapp/gem", False))

                # 3) Exact sessionId match in `session-<ts>-<first8>.json` -> resume=True
                (gem_chats / "session-2026-11-02T10-37-f38d582b.json").write_text(
                    json.dumps({"sessionId": gem_uuid})
                )
                desk.write_json(
                    state / "streams.json",
                    {
                        "webapp/gem": {
                            "id": "webapp/gem",
                            "project": "webapp",
                            "stream": "gem",
                            "dir": str(proj),
                            "parked": True,
                            "history": [desk.segment("gemini", gem_uuid)],
                        },
                    },
                )
                with (
                    mock.patch.object(Path, "home", return_value=root),
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    mock.patch.object(desk, "remember_conversation", return_value=gem_uuid),
                    mock.patch.object(
                        desk,
                        "start",
                        side_effect=lambda entry, resume=False, **kw: gem_restores.append((entry["id"], resume)),
                    ),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(desk.main(["restore", "webapp/gem"]), 0)
                self.assertEqual(gem_restores[-1], ("webapp/gem", True))

                # `desk reload`: refuses stopped streams, refuses real `state_of` `"busy"` /
                # `"needs you: ..."` without --force, succeeds with --force, and reloads an idle
                # Pi stream in-place with resume=True.
                desk.write_json(
                    state / "streams.json",
                    {
                        "webapp/pi": {
                            "id": "webapp/pi",
                            "project": "webapp",
                            "stream": "pi",
                            "dir": str(proj),
                            "parked": False,
                            "history": [desk.segment("pi", None)],
                        },
                    },
                )
                live_sessions = {desk.tmux_name("webapp/pi"): {"command": "pi", "pane": "%77"}}
                reloaded: list[tuple[str, bool]] = []
                stopped: list[str] = []
                # Stopped/not running -> refused
                with (
                    mock.patch.object(desk, "open_sessions", return_value={}),
                    contextlib.redirect_stderr(io.StringIO()),
                ):
                    self.assertEqual(desk.main(["reload", "webapp/pi"]), 1)

                # Real `state_of` raw status strings ("busy", "needs you: ...") -> refused without --force
                for busy_state in ("busy", "needs you: permission"):
                    with (
                        mock.patch.object(desk, "open_sessions", return_value=dict(live_sessions)),
                        mock.patch.object(desk, "claude_agents", return_value={}),
                        mock.patch.object(desk, "state_of", return_value=(busy_state, "running")),
                        contextlib.redirect_stderr(io.StringIO()),
                    ):
                        self.assertEqual(desk.main(["reload", "webapp/pi"]), 1)

                # With --force -> stops old session and restarts with resume=True
                with (
                    mock.patch.object(desk, "open_sessions", return_value=dict(live_sessions)),
                    mock.patch.object(desk, "claude_agents", return_value={}),
                    mock.patch.object(desk, "state_of", return_value=("busy", "running")),
                    mock.patch.object(desk, "remember_conversation", return_value="pi-conv-1"),
                    mock.patch.object(desk, "stop_agent", side_effect=lambda e: stopped.append(e["id"])),
                    mock.patch.object(
                        desk,
                        "start",
                        side_effect=lambda e, resume=False, **kw: reloaded.append((e["id"], resume)),
                    ),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(desk.main(["reload", "webapp/pi", "--force"]), 0)
                self.assertEqual(stopped, [])
                self.assertEqual(reloaded, [("webapp/pi", True)])

                # Two Pi streams sharing one folder each keep their own `--session-id <uuid>` on reload!
                desk.write_json(
                    state / "streams.json",
                    {
                        "webapp/pi-a": {
                            "id": "webapp/pi-a",
                            "project": "webapp",
                            "stream": "pi-a",
                            "dir": str(proj),
                            "parked": False,
                            "history": [desk.segment("pi", "pi-uuid-a")],
                        },
                        "webapp/pi-b": {
                            "id": "webapp/pi-b",
                            "project": "webapp",
                            "stream": "pi-b",
                            "dir": str(proj),
                            "parked": True,
                            "history": [desk.segment("pi", "pi-uuid-b")],
                        },
                    },
                )
                pi_a_sess = {desk.tmux_name("webapp/pi-a"): {"command": "pi", "pane": "%78"}}
                pi_a_reloads: list[bool] = []
                with (
                    mock.patch.object(desk, "open_sessions", return_value=dict(pi_a_sess)),
                    mock.patch.object(desk, "claude_agents", return_value={}),
                    mock.patch.object(desk, "state_of", return_value=("idle", "running")),
                    mock.patch.object(desk, "stop_agent"),
                    mock.patch.object(
                        desk,
                        "start",
                        side_effect=lambda e, resume=False, **kw: pi_a_reloads.append(resume),
                    ),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(desk.main(["reload", "webapp/pi-a"]), 0)
                self.assertEqual(pi_a_reloads, [True])

                # `needs_you_on_screen` across Gemini, OpenCode, Codex, and Pi
                self.assertEqual(
                    desk.needs_you_on_screen(
                        "gemini", "Run shell command?\n  Allow once\n  Allow for this session\n"
                    ),
                    "needs you: approval",
                )
                self.assertEqual(
                    desk.needs_you_on_screen(
                        "opencode", "Permission required\n  Allow once  Allow always  Reject\n"
                    ),
                    "needs you: approval",
                )
                self.assertEqual(
                    desk.needs_you_on_screen(
                        "codex", "Would you like to run `rm -rf build`?\n  Yes, proceed\n"
                    ),
                    "needs you: approval",
                )
                self.assertIsNone(desk.needs_you_on_screen("gemini", "All done.\n"))

                # `pi_like` parity: switchable_harnesses, read_only_flags, --session resume
                desk.write_json(
                    state / "config.json",
                    {
                        "harnesses": {
                            "local-pi": {"binary": "pi-local", "pi_like": True},
                        }
                    },
                )
                self.assertIn("local-pi", desk.switchable_harnesses())
                self.assertEqual(
                    desk.read_only_flags("local-pi"), ["--tools", "read,grep,find,ls"]
                )
                self.assertEqual(
                    desk.agent_command("local-pi", "pi-sess-1", "webapp/p", True, None, []),
                    ["pi-local", "--session-id", "pi-sess-1"],
                )

                # `list_saved_chats`: discovers Gemini CLI (matched by projectHash) and Pi JSONL chats
                pi_sess_dir = root / ".pi" / "agent" / "sessions" / "--webapp--"
                pi_sess_dir.mkdir(parents=True)
                pi_cid = "01a2500c-e16d-72cc-87fb-0dcbc9247ebe"
                (pi_sess_dir / f"2026-12-07T10-29-11_{pi_cid}.jsonl").write_text(
                    json.dumps(
                        {"type": "session", "id": pi_cid, "cwd": str(proj), "timestamp": "2026-12-07T10:29:11Z"}
                    )
                    + "\n"
                    + json.dumps(
                        {
                            "type": "message",
                            "message": {
                                "role": "user",
                                "content": [{"type": "text", "text": "Inspect the auth middleware"}],
                            },
                        }
                    )
                    + "\n"
                )
                proj_hash = desk.hashlib.sha256(str(proj.resolve()).encode()).hexdigest()
                gem_chat_id = "aaaaaaaa-1111-2222-3333-444444444444"
                (gem_chats / "session-2026-12-07T11-00-aaaaaaaa.json").write_text(
                    json.dumps(
                        {
                            "sessionId": gem_chat_id,
                            "projectHash": proj_hash,
                            "messages": [{"type": "user", "content": "Refactor billing queue"}],
                        }
                    )
                )
                desk.write_json(state / "projects.json", {"webapp": str(proj)})
                desk.write_json(state / "streams.json", {})
                with (
                    mock.patch.object(Path, "home", return_value=root),
                    mock.patch.dict(os.environ, {"PI_CODING_AGENT_SESSION_DIR": str(root / ".pi" / "agent" / "sessions")}),
                ):
                    found_chats = desk.list_saved_chats(limit=20)
                by_id = {c["id"]: c for c in found_chats}
                self.assertIn(pi_cid, by_id)
                self.assertEqual(by_id[pi_cid]["agent"], "pi")
                self.assertEqual(by_id[pi_cid]["project"], "webapp")
                self.assertIn("Inspect the auth middleware", by_id[pi_cid]["title"])
                self.assertIn(gem_chat_id, by_id)
                self.assertEqual(by_id[gem_chat_id]["agent"], "gemini")
                self.assertEqual(by_id[gem_chat_id]["project"], "webapp")
                self.assertIn("Refactor billing queue", by_id[gem_chat_id]["title"])

                # `desk shell --windows`: refuses newlines and non-WSL, resolves Windows cwd,
                # and writes a standard Desk companion shell request with `shell: "powershell"`.
                with contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(
                        desk.main(["shell", "--windows", "--cmd", "echo a\necho b"]), 1
                    )
                with (
                    mock.patch.object(desk, "_is_wsl", return_value=False),
                    contextlib.redirect_stderr(io.StringIO()),
                ):
                    self.assertEqual(
                        desk.main(["shell", "--windows", "--cmd", "winget --version"]), 1
                    )

                win_home_dir = root / "winhome"
                win_home_dir.mkdir()
                desk.write_json(
                    state / "streams.json",
                    {
                        "webapp/win": {
                            "id": "webapp/win",
                            "project": "webapp",
                            "stream": "win",
                            "dir": str(proj),
                            "parked": False,
                            "history": [desk.segment("claude", None)],
                        },
                    },
                )
                with (
                    mock.patch.object(desk, "_is_wsl", return_value=True),
                    mock.patch.object(
                        desk.shutil,
                        "which",
                        side_effect=lambda name: "/mnt/c/Windows/System32/powershell.exe"
                        if name == "powershell.exe"
                        else None,
                    ),
                    mock.patch.object(desk, "_win_env_var", return_value=r"C:\Users\dev"),
                    mock.patch.object(desk, "_wslpath", return_value=str(win_home_dir)),
                    mock.patch.object(desk, "wake_ui_instances", return_value=1),
                    contextlib.redirect_stdout(io.StringIO()) as out_buf,
                ):
                    rc = desk.main(
                        [
                            "shell",
                            "webapp/win",
                            "--windows",
                            "--note",
                            "Install Blender via winget",
                            "--cmd",
                            "winget install -e --id BlenderFoundation.Blender",
                        ]
                    )
                self.assertEqual(rc, 0)
                self.assertIn(
                    "opened Windows PowerShell companion shell in desk TUI for webapp/win",
                    out_buf.getvalue(),
                )
                req_data = json.loads(next((state / "shell-requests").glob("*.json")).read_text())
                self.assertEqual(req_data["shell"], "powershell")
                self.assertEqual(req_data["cwd"], str(win_home_dir))
                self.assertEqual(
                    req_data["cmd"],
                    "winget install -e --id BlenderFoundation.Blender",
                )

    def test_paste_targets_explicit_stream_without_pressing_enter(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proj = root / "webapp"
            proj.mkdir()
            state = root / "state"
            state.mkdir()
            with mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False):
                desk.write_json(desk.config_file(), {"webapp": str(proj)})
                desk.write_json(
                    desk.registry_file(),
                    {
                        "webapp/mobile": {
                            "id": "webapp/mobile",
                            "project": "webapp",
                            "stream": "mobile",
                            "dir": str(proj),
                            "parked": False,
                            "history": [desk.segment("claude", None)],
                        }
                    },
                )
                (state / "active_stream").write_text("webapp/mobile\n", encoding="utf-8")
                tmux_calls: list[tuple[str, ...]] = []
                with (
                    mock.patch.object(
                        desk,
                        "open_sessions",
                        return_value={
                            desk.tmux_name("webapp/mobile"): {
                                "command": "claude",
                                "pane": "%1",
                            }
                        },
                    ),
                    mock.patch.object(desk, "agent_exited", return_value=False),
                    mock.patch.object(
                        desk,
                        "tmux",
                        side_effect=lambda *a, **_kw: tmux_calls.append(a),
                    ),
                    contextlib.redirect_stdout(io.StringIO()) as out_buf,
                ):
                    rc = desk.main(["paste", "--stream", "webapp/mobile", "/tmp/desk-uploads/shot.png"])
                self.assertEqual(rc, 0)
                self.assertIn("pasted into webapp/mobile", out_buf.getvalue())
                self.assertEqual(
                    tmux_calls[-2],
                    ("set-buffer", "-b", tmux_calls[-2][2], "--", "/tmp/desk-uploads/shot.png"),
                )
                self.assertEqual(
                    tmux_calls[-1],
                    ("paste-buffer", "-p", "-d", "-b", tmux_calls[-2][2], "-t", "%1"),
                )
                self.assertFalse(
                    any("Enter" in call for call in tmux_calls),
                    "desk paste must never press Enter",
                )

    def test_replace_stale_local_ui_terminates_old_local_and_skips_ssh(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "state"
            state.mkdir()
            pid_file = state / "local-ui.pid"
            pid_file.write_text("424242\n", encoding="utf-8")

            # 1) SSH session must never touch local-ui.pid or kill local desk-ui
            with (
                mock.patch.dict(
                    os.environ,
                    {"DESK_HOME": str(state), "SSH_CONNECTION": "100.1.1.1 1 100.2.2.2 22"},
                    clear=False,
                ),
                mock.patch.object(desk.os, "kill") as m_kill,
            ):
                desk._replace_stale_local_ui()
                m_kill.assert_not_called()
                self.assertEqual(pid_file.read_text().strip(), "424242")

            # 2) Local launch terminates verified older desk-ui and writes current PID
            env_clean = {
                k: v
                for k, v in os.environ.items()
                if k not in ("SSH_CONNECTION", "SSH_TTY", "DESK_MULTI_UI")
            }
            env_clean["DESK_HOME"] = str(state)
            with (
                mock.patch.dict(os.environ, env_clean, clear=True),
                mock.patch.object(desk, "_pid_is_desk_ui", return_value=True),
                mock.patch.object(desk, "still_running", return_value=False),
                mock.patch.object(desk.os, "kill") as m_kill,
            ):
                desk._replace_stale_local_ui()
                m_kill.assert_called_once_with(424242, desk.signal.SIGTERM)
                self.assertEqual(pid_file.read_text().strip(), str(os.getpid()))

    def test_voice_requests_use_supported_gemini_thinking_settings(self):
        cases = [
            ("openrouter", desk.DEFAULT_VOICE_MODEL_OPENROUTER, {"effort": "low"}),
            ("openrouter", "google/gemini-3.7-flash", {"effort": "low"}),
            ("openrouter", "google/gemini-3.5-flash-lite", {"effort": "minimal"}),
            ("openrouter", "google/gemini-2.5-flash-lite", {"effort": "none"}),
            ("openrouter", "other/audio", None),
            ("gemini", "gemini-3.8-flash", {"thinkingLevel": "LOW"}),
            ("gemini", "gemini-3-flash-preview", {"thinkingLevel": "MINIMAL"}),
            ("gemini", "gemini-2.5-flash", {"thinkingBudget": 0}),
        ]
        for provider, model, expected in cases:
            with self.subTest(model=model), mock.patch.object(desk.urllib.request, "urlopen") as send:
                send.return_value.__enter__.return_value.read.return_value = b"{}"
                desk._transcribe_audio_py(b"test", "wav", "audio/wav", "Transcribe", provider, model, "test-key")
                body = json.loads(send.call_args.args[0].data)
                if provider == "openrouter":
                    self.assertEqual(body.get("reasoning"), expected)
                else:
                    self.assertEqual(body["generationConfig"].get("thinkingConfig"), expected)

    def test_voice_vocab_respects_required_reasoning(self):
        with mock.patch.object(desk.urllib.request, "urlopen") as send:
            send.return_value.__enter__.return_value.read.return_value = b'{"choices":[{"message":{"content":"[]"}}]}'
            desk._extract_vocab_terms_llm("test", "test-key", desk.DEFAULT_VOICE_MODEL_OPENROUTER)
            self.assertEqual(json.loads(send.call_args.args[0].data)["reasoning"], {"effort": "low"})

    def test_voice_samples_play_links_and_project_vocab_seeding(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            state = root / "state"
            proj = root / "acmeapp"
            state.mkdir()
            proj.mkdir()
            (proj / "Cargo.toml").write_text('[package]\nname = "acmeapp-ledger"\n', encoding="utf-8")
            (proj / "README.md").write_text("# AcmeApp\nAccounting app on LiveView & Tailscale.\n", encoding="utf-8")
            desk.write_json(state / "projects.json", {"acmeapp": {"dir": str(proj), "runner": "tmux"}})
            desk.write_json(state / "config.json", {"voice": {"api_key": "sk-or-test-key"}})

            # Create a saved voice sample
            sdir = state / "voice-samples"
            sdir.mkdir(parents=True)
            (sdir / "sample-1000.m4a").write_bytes(b"\x00\x00\x00\x18ftypM4A moov")
            desk.write_json(
                sdir / "sample-1000.json",
                {
                    "id": "sample-1000",
                    "created_at": "2026-12-09T23:00:00Z",
                    "backend": "mobile-bridge",
                    "device": "termux-aac-44100hz-96kbps",
                    "project": "acmeapp",
                    "stream_id": "acmeapp/ledger",
                    "raw_file": "sample-1000.m4a",
                    "raw_bytes": 16,
                    "raw_format": "m4a",
                    "sent_format": "wav",
                    "wall_duration_secs": 3.5,
                    "audio_duration_secs": 3.4,
                    "peak_dbfs": -9.2,
                    "rms_dbfs": -20.1,
                    "clipped_pct": 0.0,
                    "gain_applied_db": 0.0,
                    "health_flags": ["OK"],
                    "model": "google/gemini-3.8-flash",
                    "latency_ms": 620,
                    "vocab_terms_count": 12,
                    "transcript": "check AcmeApp ledger balances",
                },
            )

            with (
                mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                mock.patch.object(desk, "_tailscale_dns_name", return_value="workstation.ts.net"),
                mock.patch.object(
                    desk,
                    "_extract_vocab_terms_llm",
                    return_value=["AcmeApp", "LiveView", "Tailscale", "Stripe"],
                ) as m_extract,
            ):
                # 1) `desk voice samples --json` lists saved diagnostics
                buf = io.StringIO()
                with contextlib.redirect_stdout(buf):
                    desk.main(["voice", "samples", "--json"])
                parsed = json.loads(buf.getvalue())
                self.assertEqual(len(parsed), 1)
                self.assertEqual(parsed[0]["id"], "sample-1000")

                # 2) `desk voice play last --link-only` emits Local + Tailscale Mobile URLs
                buf = io.StringIO()
                with contextlib.redirect_stdout(buf):
                    desk.main(["voice", "play", "last", "--link-only"])
                out = buf.getvalue()
                self.assertIn("http://127.0.0.1:4475/files/raw?path=", out)
                self.assertIn("https://workstation.ts.net:4475/files/raw?path=", out)

                # 3) `desk voice vocab acmeapp --refresh` seeds cache via LLM, then `--ensure` hits cache (no 2nd LLM call!)
                buf = io.StringIO()
                with contextlib.redirect_stdout(buf):
                    desk.main(["voice", "vocab", "acmeapp", "--refresh"])
                self.assertIn("AcmeApp", buf.getvalue())
                self.assertEqual(m_extract.call_count, 1)

                desk.main(["voice", "vocab", "acmeapp", "--ensure"])
                self.assertEqual(m_extract.call_count, 1, "--ensure must skip LLM when fresh/unchanged")

                # 4) `--pin` and `--exclude` update cache and honor merge priority
                desk.main(["voice", "vocab", "acmeapp", "--pin", "PostgreSQL"])
                desk.main(["voice", "vocab", "acmeapp", "--exclude", "Stripe"])
                merged, count = desk._merge_effective_vocab_py({}, "acmeapp", "acmeapp/ledger", None)
                assert merged is not None
                self.assertIn("PostgreSQL", merged)
                self.assertNotIn("Stripe", merged)
                self.assertGreaterEqual(count, 4)

                # 5) `desk voice test last --model google/gemini-3.8-flash --raw` calls transcribe cleanly
                buf = io.StringIO()
                with (
                    mock.patch.object(
                        desk,
                        "_transcribe_audio_py",
                        return_value=("check AcmeApp ledger balances now", 410),
                    ),
                    contextlib.redirect_stdout(buf),
                ):
                    desk.main(["voice", "test", "last", "--model", "google/gemini-3.8-flash", "--raw"])
                self.assertIn("check AcmeApp ledger balances now", buf.getvalue())

                # 6) `desk voice test last --provider whisper-local --raw --url ...` sends multipart without an API key
                captured: dict[str, object] = {}

                class _FakeResp:
                    def __enter__(self):
                        return self

                    def __exit__(self, *_a):
                        return False

                    def read(self) -> bytes:
                        return b'{"text": "open settings and click save"}'

                def _fake_urlopen(req, timeout=45):
                    captured["url"] = req.full_url
                    captured["ct"] = req.get_header("Content-type") or ""
                    captured["auth"] = req.get_header("Authorization")
                    captured["body"] = req.data
                    return _FakeResp()

                desk.write_json(state / "config.json", {"voice": {}})
                buf2 = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"OPENROUTER_API_KEY": "", "GEMINI_API_KEY": ""}, clear=False),
                    mock.patch.object(desk.urllib.request, "urlopen", side_effect=_fake_urlopen),
                    contextlib.redirect_stdout(buf2),
                ):
                    desk.main(
                        [
                            "voice",
                            "test",
                            "last",
                            "--provider",
                            "whisper-local",
                            "--url",
                            "http://127.0.0.1:2023/v1/audio/transcriptions",
                            "--raw",
                        ]
                    )
                self.assertEqual(captured["url"], "http://127.0.0.1:2023/v1/audio/transcriptions")
                self.assertIn("multipart/form-data; boundary=", str(captured["ct"]))
                self.assertIsNone(captured["auth"])
                self.assertIn(b'name="file"; filename="audio.m4a"', captured["body"])
                self.assertIn(b'name="model"\r\n\r\nwhisper-1', captured["body"])
                self.assertIn("open settings and click save", buf2.getvalue())

                # 6b) Empty/None vocab must not raise AttributeError, and non-http(s) URLs must be refused
                for vp in (state / "voice-vocab").glob("*.json"):
                    vp.unlink()
                buf3 = io.StringIO()
                with (
                    mock.patch.dict(os.environ, {"OPENROUTER_API_KEY": "", "GEMINI_API_KEY": ""}, clear=False),
                    mock.patch.object(desk.urllib.request, "urlopen", side_effect=_fake_urlopen),
                    contextlib.redirect_stdout(buf3),
                ):
                    desk.main(
                        [
                            "voice",
                            "test",
                            "last",
                            "--provider",
                            "whisper-local",
                            "--url",
                            "http://127.0.0.1:2023/v1/audio/transcriptions",
                            "--vocab",
                            "",
                            "--raw",
                        ]
                    )
                self.assertIn("open settings and click save", buf3.getvalue())
                err_buf = io.StringIO()
                with contextlib.redirect_stderr(err_buf):
                    rc_bad = desk.main(
                        [
                            "voice",
                            "test",
                            "last",
                            "--provider",
                            "whisper-local",
                            "--url",
                            "file:///etc/passwd",
                            "--raw",
                        ]
                    )
                self.assertNotEqual(rc_bad, 0)
                self.assertIn("http:// or https://", err_buf.getvalue())

                # 7) desk-agy-hook pins and preserves custom `agy_like` harness names (e.g. `gui`)
                import importlib.machinery
                import importlib.util

                hook_loader = importlib.machinery.SourceFileLoader(
                    "desk_agy_hook_mod", str(Path(__file__).resolve().parents[1] / "bin" / "desk-agy-hook")
                )
                hook_spec = importlib.util.spec_from_loader(hook_loader.name, hook_loader)
                assert hook_spec is not None
                hook_mod = importlib.util.module_from_spec(hook_spec)
                hook_loader.exec_module(hook_mod)

                desk.write_json(
                    state / "config.json",
                    {"harnesses": {"gui": {"binary": "agy-gui", "agy_like": True}}},
                )
                reg_file = state / "streams.json"
                desk.write_json(
                    reg_file,
                    {
                        "acme/gui": {
                            "dir": str(state),
                            "history": [
                                {
                                    "agent": "gui",
                                    "conversation": None,
                                    "started": 1000,
                                    "ended": None,
                                    "handoff": None,
                                    "launch": "L1",
                                }
                            ],
                        }
                    },
                )
                with (
                    mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False),
                    mock.patch.object(
                        hook_mod,
                        "agy_conversation_info",
                        side_effect=lambda cid: (cid, False, {os.path.realpath(str(state))}, True),
                    ),
                ):
                    hook_mod.pin_conversation("acme/gui", "conv-root-1", True)
                    reg1 = json.loads(reg_file.read_text())
                    self.assertEqual(reg1["acme/gui"]["history"][-1]["conversation"], "conv-root-1")
                    self.assertEqual(reg1["acme/gui"]["history"][-1]["agent"], "gui")
                    # Simulate /clear switching to conv-root-2 inside the same gui pane
                    hook_mod.pin_conversation("acme/gui", "conv-root-2", True)
                    reg2 = json.loads(reg_file.read_text())
                    self.assertEqual(len(reg2["acme/gui"]["history"]), 2)
                    self.assertEqual(reg2["acme/gui"]["history"][-1]["conversation"], "conv-root-2")
                    self.assertEqual(reg2["acme/gui"]["history"][-1]["agent"], "gui")

    def test_nested_ui_guard_and_interrupted_running_tracker(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            ns_normal = desk.argparse.Namespace(popup=False)
            ns_popup = desk.argparse.Namespace(popup=True)
            with mock.patch.dict(
                os.environ,
                {"DESK_HOME": str(state), "DESK_UI": "1", "DESK_STREAM": "", "TMUX": "", "DESK_ALLOW_NESTED": ""},
                clear=False,
            ):
                with self.assertRaises(desk.Refused):
                    desk._refuse_nested_ui(ns_normal)
                desk._refuse_nested_ui(ns_popup)
            with (
                mock.patch.dict(
                    os.environ,
                    {"DESK_HOME": str(state), "DESK_UI": "", "DESK_STREAM": "acme/api", "TMUX": "", "DESK_ALLOW_NESTED": ""},
                    clear=False,
                ),
                self.assertRaises(desk.Refused),
            ):
                desk._refuse_nested_ui(ns_normal)
            with mock.patch.dict(
                os.environ,
                {"DESK_HOME": str(state), "DESK_UI": "1", "DESK_ALLOW_NESTED": "1"},
                clear=False,
            ):
                desk._refuse_nested_ui(ns_normal)

            # Running tracker promotes crashed/recreated busy streams and clears on resume or clear.
            reg = {
                "acme/api": {"id": "acme/api", "project": "acme", "stream": "api", "dir": tmp},
                "acme/web": {"id": "acme/web", "project": "acme", "stream": "web", "dir": tmp},
            }
            with mock.patch.dict(os.environ, {"DESK_HOME": str(state)}, clear=False):
                sessions = {
                    "acme/api": {"created_at": 100},
                    "acme/web": {"created_at": 100},
                }
                rs1 = desk.reconcile_running_state(
                    reg, sessions, {"acme/api": ("claude", "busy"), "acme/web": ("claude", "busy")}
                )
                self.assertEqual(sorted(rs1["active"]), ["acme/api", "acme/web"])
                self.assertEqual(rs1["interrupted"], {})

                # acme/api finishes normally (same created_at=100); acme/web dies (stopped).
                rs2 = desk.reconcile_running_state(
                    reg,
                    {"acme/api": {"created_at": 100}},
                    {"acme/api": ("claude", "idle"), "acme/web": ("claude", "stopped")},
                )
                self.assertEqual(rs2["active"], {})
                self.assertEqual(list(rs2["interrupted"]), ["acme/web"])

                # Recreated idle session keeps acme/web in interrupted until resumed or cleared.
                rs3 = desk.reconcile_running_state(
                    reg,
                    {"acme/api": {"created_at": 100}, "acme/web": {"created_at": 250}},
                    {"acme/api": ("claude", "idle"), "acme/web": ("claude", "idle")},
                )
                self.assertEqual(list(rs3["interrupted"]), ["acme/web"])

                desk.clear_interrupted_streams(["acme/web"])
                self.assertEqual(desk.load_running_state()["interrupted"], {})

    def test_wsl_gui_env_recovers_clipboard_vars_for_ssh_restored_streams(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            interop = root / "1314_interop"
            interop.write_text("")
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "DISPLAY": "",
                        "WAYLAND_DISPLAY": "",
                        "WSL_INTEROP": "",
                        "WSL2_GUI_APPS_ENABLED": "",
                        "PATH": "/usr/local/bin:/usr/bin",
                    },
                    clear=False,
                ),
                mock.patch.object(desk.Path, "exists", return_value=True),
                mock.patch.object(desk.Path, "is_dir", return_value=True),
                mock.patch.object(desk.Path, "glob", return_value=[interop]),
            ):
                env = desk._wsl_gui_env()
                self.assertEqual(env.get("DISPLAY"), ":0")
                self.assertEqual(env.get("WAYLAND_DISPLAY"), "wayland-0")
                self.assertEqual(env.get("WSL_INTEROP"), str(interop))
                self.assertEqual(env.get("WSL2_GUI_APPS_ENABLED"), "1")
                self.assertIn("/mnt/c/Windows/System32/WindowsPowerShell/v1.0", env.get("PATH", ""))


class SwitchAndReloadModelTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.workdir = Path(self.tmp.name) / "repo"
        self.workdir.mkdir()
        self.state = Path(self.tmp.name) / "state"
        self.state.mkdir()
        env_patch = mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}, clear=False)
        env_patch.start()
        self.addCleanup(env_patch.stop)

    def test_switch_to_claude_passes_explicit_model_and_persists_on_segment(self):
        entry = {
            "id": "acme/api",
            "project": "acme",
            "stream": "api",
            "dir": str(self.workdir),
            "parked": False,
            "history": [desk.segment("agy", "agy-1")],
        }
        seen_cmds: list[list[str]] = []

        def fake_start(ent, resume, extra=None, prompt=None, yolo=False):
            cmd = desk.agent_command(
                desk.harness_of(ent),
                desk.conversation_of(ent),
                ent["id"],
                resume,
                ent.get("worktree"),
                [*(extra or []), *(["--model", desk.current(ent)["model"]] if desk.current(ent).get("model") else [])],
                prompt,
                yolo=yolo,
            )
            seen_cmds.append(cmd)

        with (
            mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}, clear=False),
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "remember_conversation", return_value="agy-1"),
            mock.patch.object(desk, "needs_handoff", return_value=False),
            mock.patch.object(desk, "kill_session_tree"),
            mock.patch.object(desk, "clear_agy_status"),
            mock.patch.object(desk, "_fable_exhausted_from_desk", return_value=False),
            mock.patch.object(desk, "start", side_effect=fake_start),
        ):
            desk.write_json(desk.registry_file(), {"acme/api": entry})
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                desk.main(["switch", "acme/api", "--to", "claude", "--model", "sonnet"])
            saved = desk.read_json(desk.registry_file())["acme/api"]
            self.assertEqual(desk.current(saved).get("model"), "sonnet")
            self.assertIn("--model", seen_cmds[0])
            self.assertEqual(seen_cmds[0][seen_cmds[0].index("--model") + 1], "sonnet")

    def test_switch_to_claude_defaults_to_opus_when_fable_exhausted(self):
        entry = {
            "id": "acme/api",
            "project": "acme",
            "stream": "api",
            "dir": str(self.workdir),
            "parked": False,
            "history": [desk.segment("agy", "agy-1")],
        }
        with (
            mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}, clear=False),
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "remember_conversation", return_value="agy-1"),
            mock.patch.object(desk, "needs_handoff", return_value=False),
            mock.patch.object(desk, "kill_session_tree"),
            mock.patch.object(desk, "clear_agy_status"),
            mock.patch.object(desk, "_fable_exhausted_from_desk", return_value=True),
            mock.patch.object(desk, "start"),
        ):
            desk.write_json(desk.registry_file(), {"acme/api": entry})
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                desk.main(["switch", "acme/api", "--to", "claude"])
            saved = desk.read_json(desk.registry_file())["acme/api"]
            self.assertEqual(desk.current(saved).get("model"), "opus")
            self.assertIn("Fable limit is exhausted", out.getvalue())

    def test_switch_to_local_claude_like_keeps_its_model_when_fable_exhausted(self):
        entry = {
            "id": "acme/api",
            "project": "acme",
            "stream": "api",
            "dir": str(self.workdir),
            "parked": False,
            "history": [desk.segment("agy", "agy-1")],
        }
        with (
            mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}, clear=False),
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "remember_conversation", return_value="agy-1"),
            mock.patch.object(desk, "needs_handoff", return_value=False),
            mock.patch.object(desk, "kill_session_tree"),
            mock.patch.object(desk, "clear_agy_status"),
            mock.patch.object(desk, "_fable_exhausted_from_desk", return_value=True),
            mock.patch.object(desk, "start"),
        ):
            desk.write_json(
                desk.user_config_file(),
                {"harnesses": {"local-llm": {"binary": "claude-local", "claude_like": True}}},
            )
            desk.write_json(desk.registry_file(), {"acme/api": entry})
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                desk.main(["switch", "acme/api", "--to", "local-llm"])
            saved = desk.read_json(desk.registry_file())["acme/api"]
            self.assertEqual(desk.harness_of(saved), "local-llm")
            self.assertIsNone(desk.current(saved).get("model"))
            self.assertNotIn("Fable limit is exhausted", out.getvalue())

    def test_start_forwards_saved_segment_model_to_agent_command(self):
        entry = {
            "id": "acme/api",
            "project": "acme",
            "stream": "api",
            "dir": str(self.workdir),
            "parked": False,
            "history": [desk.segment("claude", "cl-1") | {"model": "opus"}],
        }
        captured_cmd: list[str] = []

        def fake_pane_command(cmd, gate=None):
            captured_cmd.extend(cmd)
            return "echo ok"

        with (
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "kill_grouped_views"),
            mock.patch.object(desk, "_sync_wsl_env_to_tmux", return_value={}),
            mock.patch.object(desk, "pane_command", side_effect=fake_pane_command),
            mock.patch.object(desk, "tmux", return_value=mock.Mock(stdout="%1\n")),
        ):
            desk.start(entry, resume=True)
        self.assertIn("--model", captured_cmd)
        self.assertEqual(captured_cmd[captured_cmd.index("--model") + 1], "opus")

    def test_reload_goes_ahead_over_agy_background_commands_but_not_over_its_turn(self):
        entry = {
            "id": "acme/api",
            "project": "acme",
            "stream": "api",
            "dir": str(self.workdir),
            "parked": False,
            "history": [desk.segment("agy", "agy-1")],
        }
        screen = {"text": WorkingOnScreen.AGY_COMMANDS_ONLY}
        with (
            mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}, clear=False),
            mock.patch.object(
                desk,
                "open_sessions",
                side_effect=lambda: {
                    desk.tmux_name("acme/api"): {
                        "pane": "%9",
                        "attached": False,
                        "screen": screen["text"],
                    }
                },
            ),
            mock.patch.object(desk, "state_of", return_value=("busy", "")),
            mock.patch.object(desk, "claude_agents", return_value={}),
            mock.patch.object(desk, "remember_conversation", return_value="agy-1"),
            mock.patch.object(desk, "stop_agent") as stopped,
            mock.patch.object(desk, "start"),
        ):
            desk.write_json(desk.registry_file(), {"acme/api": entry})
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
                self.assertEqual(desk.main(["reload", "acme/api"]), 0, out.getvalue())
            stopped.assert_not_called()

            screen["text"] = WorkingOnScreen.AGY_COMMANDS_ONLY.replace("? for shortcuts", "esc to cancel")
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
                self.assertEqual(desk.main(["reload", "acme/api"]), 1)
            self.assertIn("pass --force to reload anyway", out.getvalue())
            stopped.assert_not_called()

    def test_reload_model_sets_and_clears_claude_model_override(self):
        entry = {
            "id": "acme/api",
            "project": "acme",
            "stream": "api",
            "dir": str(self.workdir),
            "parked": False,
            "history": [desk.segment("claude", "cl-1")],
        }
        sessions = {desk.tmux_name("acme/api"): {"pane": "%9", "attached": False}}
        with (
            mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}, clear=False),
            mock.patch.object(desk, "open_sessions", side_effect=lambda: dict(sessions)),
            mock.patch.object(desk, "state_of", return_value=("idle", "")),
            mock.patch.object(desk, "claude_agents", return_value={}),
            mock.patch.object(desk, "remember_conversation", return_value="cl-1"),
            mock.patch.object(desk, "stop_agent"),
            mock.patch.object(desk, "has_conversation", return_value=True),
            mock.patch.object(desk, "start"),
        ):
            desk.write_json(desk.registry_file(), {"acme/api": entry})
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                desk.main(["reload", "acme/api", "--model", "opus"])
            saved = desk.read_json(desk.registry_file())["acme/api"]
            self.assertEqual(desk.current(saved).get("model"), "opus")
            self.assertIn("model: opus", out.getvalue())

            out2 = io.StringIO()
            with contextlib.redirect_stdout(out2):
                desk.main(["reload", "acme/api", "--model", "default"])
            saved2 = desk.read_json(desk.registry_file())["acme/api"]
            self.assertNotIn("model", desk.current(saved2))

    def test_parallel_codex_switch_never_claims_sibling_stream_conversation(self):
        codex_home = self.state / "codex-home"
        day = codex_home / "sessions" / "2026" / "12" / "13"
        day.mkdir(parents=True)
        now = int(time.time())
        stamp_a = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now - 1))
        stamp_b = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now))

        handoff_plans = str(self.state / "handoffs" / "acme" / "plans" / "20261213-170000-agy-to-codex.md")
        handoff_ready = str(self.state / "handoffs" / "acme" / "readiness" / "20261213-170001-agy-to-codex.md")

        def write_rollout(cid: str, ts: str, prompt_text: str | None) -> Path:
            p = day / f"rollout-2026-12-13T17-00-00-{cid}.jsonl"
            lines = [
                json.dumps({"type": "session_meta", "payload": {"id": cid, "cwd": str(self.workdir), "timestamp": ts}})
            ]
            if prompt_text is not None:
                lines.append(
                    json.dumps(
                        {
                            "type": "response_item",
                            "payload": {
                                "type": "message",
                                "role": "user",
                                "content": [{"type": "input_text", "text": prompt_text}],
                            },
                        }
                    )
                )
            p.write_text("\n".join(lines) + "\n")
            return p

        write_rollout(
            "codex-plans-1",
            stamp_a,
            desk.FIRST_PROMPT.format(stream="acme/plans", source="agy", path=handoff_plans),
        )
        write_rollout(
            "codex-ready-1",
            stamp_b,
            desk.FIRST_PROMPT.format(stream="acme/readiness", source="agy", path=handoff_ready),
        )
        write_rollout("codex-fresh-1", stamp_b, "hello fresh stream")

        seg_plans = desk.segment("codex", None)
        seg_plans["started"] = now
        seg_plans["handoff"] = handoff_plans
        seg_ready = desk.segment("codex", None)
        seg_ready["started"] = now
        seg_ready["handoff"] = handoff_ready
        seg_fresh = desk.segment("codex", None)
        seg_fresh["started"] = now

        entry_plans = {"id": "acme/plans", "dir": str(self.workdir), "history": [seg_plans]}
        entry_ready = {"id": "acme/readiness", "dir": str(self.workdir), "history": [seg_ready]}
        entry_fresh = {"id": "acme/fresh", "dir": str(self.workdir), "history": [seg_fresh]}
        stale_registry = {
            "acme/plans": entry_plans,
            "acme/readiness": entry_ready,
            "acme/fresh": entry_fresh,
        }

        with mock.patch.dict(
            os.environ,
            {"DESK_HOME": str(self.state), "CODEX_HOME": str(codex_home)},
            clear=False,
        ):
            # Even when acme/plans has NOT claimed codex-plans-1 yet, readiness must match ONLY its own handoff.
            self.assertEqual(desk.find_conversation(entry_ready, stale_registry), "codex-ready-1")
            # A non-handoff fresh stream must skip both handoff rollouts and pick only the non-handoff rollout.
            self.assertEqual(desk.find_conversation(entry_fresh, stale_registry), "codex-fresh-1")

            # Stale in-memory registry vs fresh disk claim: if disk already claims codex-fresh-1 for another stream,
            # remember_conversation must re-read disk and never pin a duplicate ID.
            disk_reg = json.loads(json.dumps(stale_registry))
            disk_reg["acme/other"] = {
                "id": "acme/other",
                "dir": str(self.workdir),
                "history": [desk.segment("codex", "codex-fresh-1")],
            }
            desk.write_json(desk.registry_file(), disk_reg)
            self.assertIsNone(desk.remember_conversation(stale_registry, entry_fresh, wait=0))
            self.assertIsNone(desk.conversation_of(desk.read_json(desk.registry_file())["acme/fresh"]))

    def test_switch_refuses_to_resume_poisoned_sibling_codex_conversation(self):
        codex_home = self.state / "codex-home"
        day = codex_home / "sessions" / "2026" / "12" / "11"
        day.mkdir(parents=True)
        poison_id = "01a26222-aead-79c2-8538-e066ece682a3"
        plans_handoff = str(self.state / "handoffs" / "acme" / "plans" / "20261211-004608-agy-to-codex.md")
        rollout = day / f"rollout-2026-12-11T00-46-09-{poison_id}.jsonl"
        rollout.write_text(
            "\n".join(
                [
                    json.dumps(
                        {
                            "type": "session_meta",
                            "payload": {
                                "id": poison_id,
                                "cwd": str(self.workdir),
                                "timestamp": "2026-12-10T22:46:09Z",
                            },
                        }
                    ),
                    json.dumps(
                        {
                            "type": "response_item",
                            "payload": {
                                "type": "message",
                                "role": "user",
                                "content": [
                                    {
                                        "type": "input_text",
                                        "text": desk.FIRST_PROMPT.format(
                                            stream="acme/plans",
                                            source="agy",
                                            path=plans_handoff,
                                        ),
                                    }
                                ],
                            },
                        }
                    ),
                ]
            )
            + "\n"
        )

        # acme/readiness has acme/plans's Codex conversation poisoned in its history from an earlier race.
        old_codex = desk.segment("codex", poison_id)
        old_codex["ended"] = int(time.time()) - 100
        old_codex["handoff"] = str(self.state / "handoffs" / "acme" / "readiness" / "20261211-004613-agy-to-codex.md")
        cur_agy = desk.segment("agy", "agy-ready-1")
        entry = {
            "id": "acme/readiness",
            "project": "acme",
            "stream": "readiness",
            "dir": str(self.workdir),
            "parked": False,
            "history": [old_codex, cur_agy],
        }
        new_handoff = self.state / "handoffs" / "acme" / "readiness" / "20261213-173700-agy-to-codex.md"

        with (
            mock.patch.dict(
                os.environ,
                {"DESK_HOME": str(self.state), "CODEX_HOME": str(codex_home)},
                clear=False,
            ),
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "needs_handoff", return_value=True),
            mock.patch.object(desk, "write_handoff", return_value=new_handoff),
            mock.patch.object(desk, "kill_session_tree"),
            mock.patch.object(desk, "clear_agy_status"),
            mock.patch.object(desk, "start") as start_mock,
            mock.patch.object(desk, "remember_conversation", return_value=None),
        ):
            desk.write_json(desk.registry_file(), {"acme/readiness": entry})
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                desk.main(["switch", "acme/readiness", "--to", "codex"])
            # Must NOT resume the poisoned sibling conversation; must start fresh with readiness's handoff.
            self.assertEqual(start_mock.call_args.kwargs["resume"], False)
            self.assertIsNone(desk.conversation_of(start_mock.call_args.args[0]))
            self.assertIn("in a new conversation", out.getvalue())

        # Renamed stream sanity check: if entry's own history recorded the pre-rename handoff path, it IS allowed.
        renamed_entry = {
            "id": "acme/plans-v2",
            "dir": str(self.workdir),
            "history": [{"agent": "codex", "conversation": poison_id, "handoff": plans_handoff}],
        }
        with mock.patch.dict(os.environ, {"CODEX_HOME": str(codex_home)}, clear=False):
            self.assertTrue(
                desk._conversation_belongs_to_stream(
                    "codex", poison_id, renamed_entry, {"acme/plans-v2": renamed_entry}
                )
            )

    def test_codex_busy_on_screen_detects_running_tool_lines(self):
        running = (
            "    ▸ 3 tool calls · Running npm test\n"
            "────────────────────────\n"
            "› Ask Codex to do anything\n"
            "  ← for agents · ? for shortcuts\n"
        )
        done = (
            "    ▸ Ran 3 commands\n"
            "────────────────────────\n"
            "› Ask Codex to do anything\n"
            "  ← for agents · ? for shortcuts\n"
        )
        self.assertTrue(desk.busy_on_screen("codex", running))
        self.assertFalse(desk.busy_on_screen("codex", done))

    def test_non_overlapping_unbound_codex_streams_and_reverted_rollouts_resolve_uniquely(self):
        codex_home = self.state / "codex-home"
        day_old = codex_home / "sessions" / "2026" / "12" / "12"
        day_new = codex_home / "sessions" / "2026" / "12" / "15"
        day_old.mkdir(parents=True)
        day_new.mkdir(parents=True)

        now = int(time.time())
        old_start = now - 3 * 86400
        new_start = now - 10
        old_ts1 = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(old_start + 3))
        old_ts2 = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(old_start + 3600))
        new_ts = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(new_start + 3))

        # Older stream has two rollout files sharing the SAME conversation id (reverted/branched).
        for fname, ts in [
            ("rollout-2026-12-12T04-08-16-codex-old-1.jsonl", old_ts1),
            ("rollout-2026-12-12T05-08-16-codex-old-1_turn2.jsonl", old_ts2),
        ]:
            (day_old / fname).write_text(
                json.dumps(
                    {
                        "type": "session_meta",
                        "payload": {"id": "codex-old-1", "cwd": str(self.workdir), "timestamp": ts},
                    }
                )
                + "\n"
            )
        (day_new / "rollout-2026-12-15T14-30-44-codex-new-1.jsonl").write_text(
            json.dumps(
                {
                    "type": "session_meta",
                    "payload": {"id": "codex-new-1", "cwd": str(self.workdir), "timestamp": new_ts},
                }
            )
            + "\n"
        )

        seg_old = desk.segment("codex", None)
        seg_old["started"] = old_start
        seg_new = desk.segment("codex", None)
        seg_new["started"] = new_start
        entry_old = {"id": "acme/website", "dir": str(self.workdir), "history": [seg_old]}
        entry_new = {"id": "acme/proposal", "dir": str(self.workdir), "history": [seg_new]}
        reg = {"acme/website": entry_old, "acme/proposal": entry_new}

        with mock.patch.dict(
            os.environ,
            {"DESK_HOME": str(self.state), "CODEX_HOME": str(codex_home)},
            clear=False,
        ):
            self.assertEqual(desk.find_conversation(entry_old, reg), "codex-old-1")
            # Until the older peer is bound, the newer peer refuses to guess (guards lazy prompts).
            self.assertIsNone(desk.find_conversation(entry_new, reg))

            # Passive bind_live_conversations binds oldest-first so both streams bind cleanly.
            desk.write_json(desk.registry_file(), reg)
            live_sessions = {
                desk.tmux_name("acme/website"): {"pane": "%1", "attached": False},
                desk.tmux_name("acme/proposal"): {"pane": "%2", "attached": False},
            }
            desk.bind_live_conversations(reg, live_sessions)
            saved = desk.read_json(desk.registry_file())
            self.assertEqual(desk.conversation_of(saved["acme/website"]), "codex-old-1")
            self.assertEqual(desk.conversation_of(saved["acme/proposal"]), "codex-new-1")

    def test_switch_refuses_before_interrupt_when_ambiguous_and_allows_fresh_overlapping_streams(self):
        now = int(time.time())
        codex_home = self.state / "codex_ambig"
        day_dir = codex_home / "sessions" / "2026" / "12" / "16"
        day_dir.mkdir(parents=True)

        seg_a = desk.segment("codex", None)
        seg_a["started"] = now
        seg_b = desk.segment("codex", None)
        seg_b["started"] = now + 2
        entry_a = {
            "id": "acme/alpha",
            "project": "acme",
            "stream": "alpha",
            "dir": str(self.workdir),
            "parked": False,
            "history": [seg_a],
        }
        entry_b = {
            "id": "acme/beta",
            "project": "acme",
            "stream": "beta",
            "dir": str(self.workdir),
            "parked": False,
            "history": [seg_b],
        }
        reg = {"acme/alpha": entry_a, "acme/beta": entry_b}

        # 1) Two fresh overlapping streams with ZERO candidate files on disk remain switchable!
        with (
            mock.patch.dict(
                os.environ,
                {"DESK_HOME": str(self.state), "CODEX_HOME": str(codex_home)},
                clear=False,
            ),
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "start") as start_mock,
            mock.patch.object(desk, "publish_start"),
        ):
            desk.write_json(desk.registry_file(), reg)
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                code_fresh = desk.main(["switch", "acme/alpha", "--to", "agy"])
            self.assertEqual(code_fresh, 0)
            start_mock.assert_called_once()

        # 2) Once an unclaimed candidate file exists, --now MUST refuse BEFORE sending Escape!
        ts_iso = desk.datetime.datetime.fromtimestamp(now + 5, tz=desk.datetime.timezone.utc).isoformat().replace("+00:00", "Z")
        (day_dir / "rollout-2026-12-16T00-00-05-codex-ambig-1.jsonl").write_text(
            json.dumps(
                {
                    "type": "session_meta",
                    "payload": {"id": "codex-ambig-1", "cwd": str(self.workdir), "timestamp": ts_iso},
                }
            )
            + "\n"
        )
        live = {desk.tmux_name("acme/alpha"): {"pane": "%9", "attached": False, "command": "codex"}}
        with (
            mock.patch.dict(
                os.environ,
                {"DESK_HOME": str(self.state), "CODEX_HOME": str(codex_home)},
                clear=False,
            ),
            mock.patch.object(desk, "open_sessions", return_value=live),
            mock.patch.object(desk, "state_of", return_value=("busy", "")),
            mock.patch.object(desk, "tmux") as tmux_mock,
            mock.patch.object(desk, "start") as start_mock,
        ):
            desk.write_json(desk.registry_file(), reg)
            err = io.StringIO()
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err):
                code = desk.main(["switch", "acme/alpha", "--to", "agy", "--now"])
            self.assertEqual(code, 1)
            self.assertIn("without losing context", err.getvalue())
            self.assertIn("desk bind acme/alpha", err.getvalue())
            start_mock.assert_not_called()
            # Escape must never have been sent to the busy pane!
            for call in tmux_mock.call_args_list:
                self.assertNotIn("Escape", call.args)
            saved = desk.read_json(desk.registry_file())["acme/alpha"]
            self.assertEqual(desk.harness_of(saved), "codex")

        # 3) Lazy-prompt isolation (A at T, B at T+300, candidate created at T+360):
        #    neither A (capped by upper_bound=T+299) nor B (older unbound peer A exists) mis-binds!
        seg_lazy_a = desk.segment("codex", None)
        seg_lazy_a["started"] = now - 400
        seg_lazy_b = desk.segment("codex", None)
        seg_lazy_b["started"] = now - 100
        lazy_a = {"id": "acme/lazy-a", "dir": str(self.workdir), "history": [seg_lazy_a]}
        lazy_b = {"id": "acme/lazy-b", "dir": str(self.workdir), "history": [seg_lazy_b]}
        lazy_reg = {"acme/lazy-a": lazy_a, "acme/lazy-b": lazy_b}
        with mock.patch.dict(
            os.environ,
            {"DESK_HOME": str(self.state), "CODEX_HOME": str(codex_home)},
            clear=False,
        ):
            self.assertIsNone(desk.find_conversation(lazy_a, lazy_reg))
            self.assertIn("other unbound streams", lazy_a.get("_ambiguous", ""))
            self.assertIsNone(desk.find_conversation(lazy_b, lazy_reg))
            self.assertIn("other unbound streams", lazy_b.get("_ambiguous", ""))

    def test_fork_copies_full_context_keeps_source_alive_and_supports_same_harness_and_worktree(self):
        # Initialize a tiny real git repo so --worktree can be verified end-to-end.
        subprocess.run(["git", "-C", str(self.workdir), "init", "-q"], check=True)
        subprocess.run(["git", "-C", str(self.workdir), "config", "user.email", "dev@example.com"], check=True)
        subprocess.run(["git", "-C", str(self.workdir), "config", "user.name", "Dev"], check=True)
        (self.workdir / "README.md").write_text("# Demo\n")
        subprocess.run(["git", "-C", str(self.workdir), "add", "README.md"], check=True)
        subprocess.run(["git", "-C", str(self.workdir), "commit", "-q", "-m", "init"], check=True)

        # Source stream has TWO segments (agy -> codex); fork to agy must include FULL history, not just since agy!
        seg0 = desk.segment("agy", "agy-orig-1")
        seg0["ended"] = int(time.time()) - 500
        seg1 = desk.segment("codex", "codex-orig-1")
        source_entry = {
            "id": "acme/plan",
            "project": "acme",
            "stream": "plan",
            "dir": str(self.workdir),
            "parked": False,
            "runner": "tmux",
            "history": [seg0, seg1],
        }
        def fake_happened(seg):
            if seg.get("conversation") == "agy-orig-1":
                return {"title": "Plan", "said": [("2026-12-16T01:00:00Z", "user", "First agy question")], "files": ["a.py"], "commands": [], "question": None, "record": "/tmp/agy.jsonl"}
            return {"title": "Plan", "said": [("2026-12-16T02:00:00Z", "user", "Second codex question")], "files": ["b.py"], "commands": [], "question": None, "record": "/tmp/codex.jsonl"}

        with (
            mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}, clear=False),
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "ask_desk", return_value={"summary": "Summary text", "desk": "Nothing pending."}),
            mock.patch.object(desk, "happened", side_effect=fake_happened),
            mock.patch.object(desk, "start") as start_mock,
            mock.patch.object(desk, "publish_start", side_effect=lambda e, fn: desk.update_registry(fn)),
            mock.patch.object(desk, "remember_conversation", return_value=None),
        ):
            desk.write_json(desk.config_file(), {"acme": str(self.workdir)})
            desk.write_json(desk.registry_file(), {"acme/plan": source_entry})
            # 1) Cross-harness fork without --note: pauses after reading, shared folder, full history, source untouched.
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = desk.main(["fork", "acme/plan", "--to", "agy"])
            self.assertEqual(code, 0)
            self.assertIn("acme/plan-agy forked from acme/plan (agy)", out.getvalue())

            reg_after = desk.read_json(desk.registry_file())
            self.assertEqual(reg_after["acme/plan"]["history"], source_entry["history"])
            forked = reg_after["acme/plan-agy"]
            self.assertEqual(forked["forked_from"], "acme/plan")
            self.assertEqual(forked["dir"], str(self.workdir))
            self.assertIsNone(forked["worktree"])
            handoff_path = Path(forked["history"][0]["handoff"])
            self.assertTrue(handoff_path.is_file())
            handoff_text = handoff_path.read_text()
            self.assertIn("First agy question", handoff_text)
            self.assertIn("Second codex question", handoff_text)

            prompt1 = start_mock.call_args.kwargs["prompt"]
            self.assertIn("Change nothing yet", prompt1)
            self.assertIn("same folder", prompt1)
            self.assertEqual(desk._parse_handoff_marker(prompt1), ("acme/plan-agy", str(handoff_path)))
            self.assertTrue(desk._is_desk_bootstrap_prompt(prompt1))

            # 2) Same-harness fork (codex -> codex) with --note and --worktree: carries on in a real git worktree.
            out2 = io.StringIO()
            with contextlib.redirect_stdout(out2):
                code2 = desk.main(["fork", "acme/plan", "--to", "codex", "--worktree", "--note", "Try approach B"])
            self.assertEqual(code2, 0)
            reg_after2 = desk.read_json(desk.registry_file())
            forked2 = reg_after2["acme/plan-codex"]
            self.assertEqual(forked2["worktree"], "plan-codex")
            self.assertTrue(Path(forked2["dir"]).is_dir())
            self.assertNotEqual(Path(forked2["dir"]).resolve(), self.workdir.resolve())
            prompt2 = start_mock.call_args.kwargs["prompt"]
            self.assertIn("Carry on with the note", prompt2)
            self.assertIn("own git worktree", prompt2)
            self.assertEqual(
                desk._parse_handoff_marker(prompt2),
                ("acme/plan-codex", forked2["history"][0]["handoff"]),
            )

    def test_claude_background_agents_keep_stream_busy_until_completed(self):
        transcript = self.state / "claude-bg.jsonl"
        now = time.time()
        started_ms = int((now - 120) * 1000)
        ts_launch = desk.datetime.datetime.fromtimestamp(now - 60, tz=desk.datetime.timezone.utc).isoformat().replace("+00:00", "Z")
        ts_done_turn = desk.datetime.datetime.fromtimestamp(now - 30, tz=desk.datetime.timezone.utc).isoformat().replace("+00:00", "Z")
        ts_notify = desk.datetime.datetime.fromtimestamp(now - 10, tz=desk.datetime.timezone.utc).isoformat().replace("+00:00", "Z")
        base_lines = [
            json.dumps({
                "type": "user",
                "timestamp": ts_launch,
                "toolUseResult": {"isAsync": True, "status": "async_launched", "agentId": "a111"},
            }),
            json.dumps({"type": "system", "subtype": "turn_duration", "timestamp": ts_done_turn}),
        ]
        transcript.write_text("\n".join(base_lines) + "\n")
        seen = {"status": "busy", "startedAt": started_ms}
        idle_screen = "────────────────────\n❯ \n────────────────────\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 4 agents\n"
        bg_screen = (
            "────────────────────\n❯ \n────────────────────\n"
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 4 agents · ↓ to manage\n"
            "  ● main\n"
            "  ◯ general-purpose  Searching critique.md   9m 49s · ↓ 231.2k tokens\n"
        )

        with mock.patch.object(desk, "transcript_of", return_value=transcript):
            # Even with main turn_duration finished and a narrow/idle screen, open async_launched keeps busy.
            self.assertEqual(desk._claude_effective_status("cid-1", seen, idle_screen), "busy")
            # Active background-agent footer/rows also keep busy.
            self.assertTrue(desk._claude_screen_has_background_agents(bg_screen))
            self.assertFalse(desk._claude_screen_has_background_agents(idle_screen))

            # Once <task-notification> arrives for a111 and screen no longer shows background agents, it becomes idle.
            transcript.write_text(
                "\n".join(
                    base_lines
                    + [
                        json.dumps({
                            "type": "user",
                            "timestamp": ts_notify,
                            "message": {"content": "<task-notification>\n<task-id>a111</task-id>\n</task-notification>"},
                        }),
                        json.dumps({"type": "system", "subtype": "turn_duration", "timestamp": ts_notify}),
                    ]
                )
                + "\n"
            )
            self.assertEqual(desk._claude_effective_status("cid-1", seen, idle_screen), "idle")

    @unittest.skipUnless(Path("/proc").is_dir(), "requires Linux /proc process tree reaping")
    def test_reap_process_tree_terminates_detached_children_and_guards_pid_reuse(self):
        # Spawn a real isolated session leader + grandchild that ignores SIGHUP (simulating MCP server).
        child_script = (
            "import signal, subprocess, sys, time\n"
            "signal.signal(signal.SIGHUP, signal.SIG_IGN)\n"
            "gc = subprocess.Popen([sys.executable, '-c', "
            "'import signal, time; signal.signal(signal.SIGHUP, signal.SIG_IGN); time.sleep(60)'])\n"
            "print(gc.pid, flush=True)\n"
            "time.sleep(60)\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", child_script],
            start_new_session=True,
            stdout=subprocess.PIPE,
            text=True,
        )
        try:
            gc_pid = int(proc.stdout.readline().strip())
            tree = desk._collect_session_tree([proc.pid])
            self.assertIn(proc.pid, tree)
            self.assertIn(gc_pid, tree)

            # Wrong starttime guard: passing a mismatched starttime must never kill our own process!
            self.assertEqual(desk._reap_process_tree({os.getpid(): -1}, sighup_grace=0.05, sigterm_grace=0.05, sigkill_grace=0.05), 0)

            reaped = desk._reap_process_tree(tree, sighup_grace=0.05, sigterm_grace=1.0, sigkill_grace=0.5)
            self.assertGreaterEqual(reaped, 2)
            proc.wait(timeout=2)
            # Grandchild must be genuinely dead (not an orphan).
            with self.assertRaises(ProcessLookupError):
                os.kill(gc_pid, 0)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=2)

    def test_park_inactive_and_restore_all_respect_active_current_and_gpu_streams(self):
        desk.write_json(desk.config_file(), {"acme": str(self.workdir)})
        reg = {
            "acme/idle-1": {"id": "acme/idle-1", "project": "acme", "stream": "idle-1", "dir": str(self.workdir), "parked": False, "history": [desk.segment("claude", "c-1")]},
            "acme/busy-1": {"id": "acme/busy-1", "project": "acme", "stream": "busy-1", "dir": str(self.workdir), "parked": False, "history": [desk.segment("claude", "c-2")]},
            "acme/wait-1": {"id": "acme/wait-1", "project": "acme", "stream": "wait-1", "dir": str(self.workdir), "parked": False, "history": [desk.segment("codex", "x-1")]},
            "acme/curr-1": {"id": "acme/curr-1", "project": "acme", "stream": "curr-1", "dir": str(self.workdir), "parked": False, "history": [desk.segment("agy", "a-1")]},
            "acme/gpu-1": {"id": "acme/gpu-1", "project": "acme", "stream": "gpu-1", "dir": str(self.workdir), "parked": True, "history": [desk.segment("local-llm", "s-1")]},
        }
        desk.write_json(desk.registry_file(), reg)
        live_sessions = {
            desk.tmux_name("acme/idle-1"): {"pane": "%1", "attached": False, "command": "claude"},
            desk.tmux_name("acme/busy-1"): {"pane": "%2", "attached": False, "command": "claude"},
            desk.tmux_name("acme/wait-1"): {"pane": "%3", "attached": False, "command": "codex"},
            desk.tmux_name("acme/curr-1"): {"pane": "%4", "attached": True, "command": "agy"},
        }
        fake_states = {
            "acme/idle-1": ("idle", ""),
            "acme/busy-1": ("busy", ""),
            "acme/wait-1": ("needs you: approval", ""),
            "acme/curr-1": ("idle", "yes"),
        }
        harnesses = {
            **desk.DEFAULT_HARNESSES,
            "local-llm": {"binary": "opencode-local", "exclusive_slot": "gpu", "opencode_like": True},
        }
        killed: list[str] = []
        started: list[str] = []

        with (
            mock.patch.dict(os.environ, {"DESK_STREAM": "acme/curr-1"}, clear=False),
            mock.patch.object(desk, "open_sessions", return_value=dict(live_sessions)),
            mock.patch.object(desk, "claude_agents", return_value={}),
            mock.patch.object(desk, "configured_harnesses", return_value=harnesses),
            mock.patch.object(desk, "state_of", side_effect=lambda e, *_a, **_k: fake_states[e["id"]]),
            mock.patch.object(desk, "remember_conversation", side_effect=lambda _r, e, **_k: desk.conversation_of(e)),
            mock.patch.object(desk, "_session_pane_pids", return_value=[]),
            mock.patch.object(desk, "kill_session_tree", side_effect=lambda t, **_k: killed.append(t) or {}),
        ):
            # 0) Single-stream `desk park <stream> --dry-run` MUST refuse and never stop the stream!
            dry_err = io.StringIO()
            with mock.patch.object(desk, "stop_agent") as stop_mock:
                with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(dry_err):
                    self.assertEqual(desk.main(["park", "acme/idle-1", "--dry-run"]), 1)
                stop_mock.assert_not_called()
                self.assertIn("--inactive", dry_err.getvalue())

            # 1) Dry run previews without killing anything.
            dry_out = io.StringIO()
            with contextlib.redirect_stdout(dry_out):
                self.assertEqual(desk.main(["park", "--inactive", "--dry-run"]), 0)
            self.assertEqual(killed, [])
            self.assertIn("acme/idle-1", dry_out.getvalue())
            self.assertIn("Would keep 3 active", dry_out.getvalue())

            # 2) Live park --inactive parks only idle-1 and leaves busy-1, wait-1, curr-1 running.
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(desk.main(["park", "--inactive"]), 0)
            self.assertEqual(killed, [desk.tmux_name("acme/idle-1")])
            self.assertIn("Parked 1 inactive stream(s)", out.getvalue())
            self.assertIn("kept 3 active", out.getvalue())
            after_park = desk.read_json(desk.registry_file())
            self.assertTrue(after_park["acme/idle-1"]["parked"])
            self.assertFalse(after_park["acme/busy-1"]["parked"])
            self.assertFalse(after_park["acme/curr-1"]["parked"])

        # 3) restore --all activates parked non-GPU stream (idle-1) and skips GPU stream (gpu-1) by default.
        live_after_park = {k: v for k, v in live_sessions.items() if k != desk.tmux_name("acme/idle-1")}
        with (
            mock.patch.object(desk, "open_sessions", return_value=live_after_park),
            mock.patch.object(desk, "configured_harnesses", return_value=harnesses),
            mock.patch.object(desk, "remember_conversation", side_effect=lambda _r, e, **_k: desk.conversation_of(e)),
            mock.patch.object(desk, "has_conversation", return_value=True),
            mock.patch.object(desk, "start", side_effect=lambda e, **_k: started.append(e["id"])),
        ):
            out_r = io.StringIO()
            with contextlib.redirect_stdout(out_r):
                self.assertEqual(desk.main(["restore", "--all"]), 0)
            self.assertEqual(started, ["acme/idle-1"])
            self.assertIn("Activated 1 stream(s)", out_r.getvalue())
            self.assertIn("skipped 1 GPU-slot", out_r.getvalue())
            after_restore = desk.read_json(desk.registry_file())
            self.assertFalse(after_restore["acme/idle-1"]["parked"])
            self.assertTrue(after_restore["acme/gpu-1"]["parked"])

    def test_park_quiesces_opencode_session_pauses_goal_and_clears_wake_on_restart(self):
        oc_db = self.state / "opencode.db"
        conn = desk.sqlite3.connect(str(oc_db))
        conn.executescript(
            """
            CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                directory TEXT,
                title TEXT,
                time_created INTEGER,
                time_updated INTEGER,
                time_busy INTEGER,
                time_idle INTEGER,
                time_suspended INTEGER,
                resume_attempts INTEGER,
                idle_outcome TEXT
            );
            CREATE TABLE session_inbox (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                wake_on_restart INTEGER
            );
            CREATE TABLE kv (
                key TEXT PRIMARY KEY,
                value TEXT
            );
            """
        )
        now_ms = int(time.time() * 1000)
        goal_prefix = desk._OPENCODE_GOAL_KV_PREFIX
        conn.execute(
            "INSERT INTO session_v2 VALUES (?, NULL, ?, 'target', ?, ?, ?, ?, ?, 2, NULL)",
            ("ses_park_me", str(self.workdir), now_ms - 5000, now_ms - 1000, now_ms - 1000, now_ms - 4000, now_ms - 2000),
        )
        conn.execute(
            "INSERT INTO session_v2 VALUES (?, NULL, ?, 'live-peer', ?, ?, ?, ?, ?, 1, NULL)",
            ("ses_peer_live", str(self.workdir), now_ms - 5000, now_ms - 1000, now_ms - 1000, now_ms - 4000, now_ms - 2000),
        )
        conn.execute("INSERT INTO session_inbox VALUES ('m1', 'ses_park_me', 1)")
        conn.execute("INSERT INTO session_inbox VALUES ('m2', 'ses_peer_live', 1)")
        conn.execute(
            "INSERT INTO kv VALUES (?, ?)",
            (
                goal_prefix + "ses_park_me",
                json.dumps({"id": "g1", "status": "active", "objective": "Build thing", "updatedAt": now_ms - 3000}),
            ),
        )
        conn.execute(
            "INSERT INTO kv VALUES (?, ?)",
            (
                goal_prefix + "ses_peer_live",
                json.dumps({"id": "g2", "status": "active", "objective": "Peer task", "updatedAt": now_ms - 3000}),
            ),
        )
        conn.commit()
        conn.close()

        harnesses = {
            **desk.DEFAULT_HARNESSES,
            "local-llm": {"binary": "opencode-local", "opencode_like": True, "exclusive_slot": "gpu"},
        }
        reg = {
            "acme/local": {
                "id": "acme/local",
                "project": "acme",
                "stream": "local",
                "dir": str(self.workdir),
                "parked": False,
                "history": [desk.segment("local-llm", "ses_park_me")],
            },
            "acme/peer": {
                "id": "acme/peer",
                "project": "acme",
                "stream": "peer",
                "dir": str(self.workdir),
                "parked": False,
                "history": [desk.segment("local-llm", "ses_peer_live")],
            },
        }
        desk.write_json(desk.registry_file(), reg)

        with (
            mock.patch.dict(os.environ, {"DESK_OPENCODE_DB": str(oc_db)}, clear=False),
            mock.patch.object(desk, "configured_harnesses", return_value=harnesses),
            mock.patch.object(desk, "stop_agent"),
            mock.patch.object(desk, "remember_conversation", side_effect=lambda _r, e, **_k: desk.conversation_of(e)),
        ):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(desk.main(["park", "acme/local"]), 0)

        conn = desk.sqlite3.connect(str(oc_db))
        try:
            parked_row = conn.execute(
                "SELECT time_busy, time_idle, time_suspended, resume_attempts, idle_outcome FROM session_v2 WHERE id='ses_park_me'"
            ).fetchone()
            self.assertGreaterEqual(parked_row[1], parked_row[0])
            self.assertIsNone(parked_row[2])
            self.assertEqual(parked_row[3], 0)
            self.assertIsNone(parked_row[4])
            self.assertEqual(
                conn.execute("SELECT wake_on_restart FROM session_inbox WHERE id='m1'").fetchone()[0],
                0,
            )
            goal = json.loads(
                conn.execute("SELECT value FROM kv WHERE key=?", (goal_prefix + "ses_park_me",)).fetchone()[0]
            )
            self.assertEqual(goal["status"], "paused")
            self.assertEqual(goal["reason"], "Paused by desk park")

            # Live peer session in the same directory must remain completely untouched.
            peer_row = conn.execute(
                "SELECT time_busy, time_idle, time_suspended, resume_attempts FROM session_v2 WHERE id='ses_peer_live'"
            ).fetchone()
            self.assertGreater(peer_row[0], peer_row[1])
            self.assertIsNotNone(peer_row[2])
            self.assertEqual(peer_row[3], 1)
            self.assertEqual(
                conn.execute("SELECT wake_on_restart FROM session_inbox WHERE id='m2'").fetchone()[0],
                1,
            )
            peer_goal = json.loads(
                conn.execute("SELECT value FROM kv WHERE key=?", (goal_prefix + "ses_peer_live",)).fetchone()[0]
            )
            self.assertEqual(peer_goal["status"], "active")
        finally:
            conn.close()

    def test_kill_session_tree_exact_target_never_reaps_prefix_sibling_and_mouse_option_applies(self):
        sock = f"desk-exact-target-{os.getpid()}-{int(time.time() * 1000) % 100000}"
        with mock.patch.dict(os.environ, {"DESK_TMUX_SOCKET": sock}, clear=False):
            try:
                res = desk.tmux("new-session", "-d", "-s", "acme/plan-codex", "sleep 30", check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                # Verify exact-target session-scoped mouse option succeeds with trailing colon.
                opt_res = desk.tmux("set-option", "-t", "=acme/plan-codex:", "mouse", "on", check=False)
                self.assertEqual(opt_res.returncode, 0, opt_res.stderr)
                self.assertEqual(
                    desk.tmux("show-options", "-t", "=acme/plan-codex:", "-v", "mouse").stdout.strip(),
                    "on",
                )
                # Killing missing prefix session `acme/plan` must NOT match or kill `acme/plan-codex`!
                self.assertEqual(desk._session_pane_pids("acme/plan"), [])
                desk.kill_session_tree("acme/plan")
                self.assertEqual(
                    desk.tmux("has-session", "-t", "=acme/plan-codex", check=False).returncode,
                    0,
                    "sibling fork session acme/plan-codex must stay alive when killing missing acme/plan",
                )
            finally:
                desk.tmux("kill-server", check=False)

    def test_agy_like_custom_harness_command_switchable_and_busy(self):
        with tempfile.TemporaryDirectory() as tmp:
            cfg_dir = Path(tmp)
            desk.write_json(
                cfg_dir / "config.json",
                {
                    "harnesses": {
                        "gui": {
                            "binary": "agy-gui",
                            "agy_like": True,
                            "worktree": False,
                            "label": "Fast GUI",
                            "tag": "ui",
                        }
                    }
                },
            )
            with mock.patch.dict(os.environ, {"DESK_HOME": str(cfg_dir)}, clear=False):
                self.assertIn("gui", desk.agy_like_harnesses())
                self.assertIn("gui", desk.switchable_harnesses())
                self.assertTrue(desk.screen_probed_harness("gui"))
                self.assertEqual(desk.read_only_flags("gui"), ["--mode", "plan"])
                self.assertEqual(
                    desk.agent_command("gui", "conv-123", "demo", True, None, [], yolo=True),
                    ["agy-gui", "--conversation", "conv-123", "--dangerously-skip-permissions"],
                )
                self.assertEqual(
                    desk.agent_command("gui", None, "demo", False, None, [], prompt="open app"),
                    ["agy-gui", "-i", "open app"],
                )
                self.assertTrue(
                    desk.busy_on_screen(
                        "gui",
                        "⠋ Thinking…\n────────\n> \n────────\nesc to cancel\n",
                    )
                )
                # Shared agy_like family triggers peer ambiguity instead of stealing each other's brain dir.
                agy_dir = cfg_dir / "agy-home"
                brain_dir = agy_dir / "brain" / "conv-from-gui"
                logs_dir = brain_dir / ".system_generated" / "logs"
                logs_dir.mkdir(parents=True)
                now_ts = time.time()
                transcript = logs_dir / "transcript.jsonl"
                transcript.write_text('{"role":"user","text":"hi"}\n', encoding="utf-8")
                os.utime(transcript, (now_ts + 2, now_ts + 2))
                os.utime(brain_dir, (now_ts + 2, now_ts + 2))
                proj_dir = cfg_dir / "proj"
                proj_dir.mkdir()
                reg = {
                    "p/a": {
                        "id": "p/a",
                        "dir": str(proj_dir),
                        "history": [{"agent": "agy", "started": now_ts}],
                    },
                    "p/b": {
                        "id": "p/b",
                        "dir": str(proj_dir),
                        "history": [{"agent": "gui", "started": now_ts + 1}],
                    },
                }
                with mock.patch.dict(os.environ, {"DESK_AGY_HOME": str(agy_dir)}):
                    self.assertIsNone(desk.find_conversation(reg["p/a"], reg))
                    self.assertIn("other unbound streams", reg["p/a"].get("_ambiguous", ""))

                # Whisper ISO language normalization accepts valid tags and drops freeform/multi-lang hints.
                self.assertEqual(desk._normalize_whisper_language("EN-US"), "en")
                self.assertEqual(desk._normalize_whisper_language("ar_EG"), "ar")
                self.assertIsNone(desk._normalize_whisper_language("auto"))
                self.assertIsNone(desk._normalize_whisper_language("en,ar"))
                self.assertIsNone(desk._normalize_whisper_language("en ar"))
                self.assertIsNone(desk._normalize_whisper_language("-en"))
