import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import socket
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

REPO = Path(__file__).resolve().parent.parent


def _load(name: str, filename: str):
    path = REPO / "bin" / filename
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


desk = _load("desk_for_agy_tests", "desk")
hook = _load("desk_agy_hook", "desk-agy-hook")


class AgyHookLifecycle(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.state = self.root / "state"
        self.state.mkdir()
        desk.write_json(
            self.state / "streams.json",
            {
                "webapp/auth": {
                    "id": "webapp/auth",
                    "project": "webapp",
                    "stream": "auth",
                    "dir": str(self.root),
                    "history": [{"agent": "agy", "conversation": "conv-agy-1"}],
                }
            },
        )
        self.env_patch = mock.patch.dict(
            os.environ,
            {
                "DESK_HOME": str(self.state),
                "DESK_STREAM": "webapp/auth",
                "TMUX_PANE": "%42",
            },
        )
        self.env_patch.start()
        self.addCleanup(self.env_patch.stop)

    def test_pre_post_and_stop_drive_needs_you_state_and_wake_socket(self):
        sock_path = self.state / "ui-wake-12345.sock"
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        srv.bind(str(sock_path))
        srv.settimeout(1.0)
        self.addCleanup(srv.close)

        tmux_calls: list[tuple[str, ...]] = []

        def fake_tmux(*args: str):
            tmux_calls.append(args)
            return subprocess.CompletedProcess(list(args), 0, stdout="", stderr="")

        entry = desk.read_json(self.state / "streams.json")["webapp/auth"]
        open_sess = {
            "webapp/auth": {
                "attached": False,
                "command": "agy",
                "pane": "%42",
                "screen": "esc to cancel\n",
            }
        }

        with mock.patch.object(hook, "tmux_run", side_effect=fake_tmux):
            # 1) PreToolUse(ask_question): sets needs you: question, marks tmux, wakes UI, returns allow.
            res = hook.handle_event(
                {
                    "hookEventName": "PreToolUse",
                    "conversationId": "conv-agy-1",
                    "toolCall": {
                        "id": "t1",
                        "name": "ask_question",
                        "args": {
                            "questions": [
                                {
                                    "question": "Pick deployment target?",
                                    "options": ["Staging", "Production"],
                                }
                            ]
                        },
                    },
                }
            )
            self.assertEqual(res, {"decision": "allow"})
            self.assertEqual(srv.recv(8), b"2")
            self.assertIn(
                ("set-option", "-t", "=webapp/auth:", "@desk", "needs you"),
                tmux_calls,
            )
            # Even with "esc to cancel" on screen, state_of reports `needs you: question`!
            self.assertEqual(
                desk.state_of(entry, open_sess, {}),
                ("needs you: question", ""),
            )

            # 2) PostToolUse(ask_question): clears waiting status and marks working.
            res2 = hook.handle_event(
                {
                    "hookEventName": "PostToolUse",
                    "conversationId": "conv-agy-1",
                    "toolCall": {"id": "t1", "name": "ask_question", "args": {}},
                }
            )
            self.assertEqual(res2, {})
            self.assertEqual(srv.recv(8), b"2")
            self.assertEqual(desk.state_of(entry, open_sess, {}), ("busy", ""))

            # 3) Stop with queued directive returns continue + reason; continuationActive stops cleanly.
            with mock.patch.object(hook, "fetch_directive", return_value="Run pytest too"):
                res3 = hook.handle_event(
                    {
                        "hookEventName": "Stop",
                        "conversationId": "conv-agy-1",
                        "terminationReason": "NO_TOOL_CALL",
                        "fullyIdle": True,
                        "continuationActive": False,
                    }
                )
                self.assertEqual(
                    res3, {"decision": "continue", "reason": "Run pytest too"}
                )
                self.assertIn(
                    ("set-option", "-t", "=webapp/auth:", "@desk", "finished"),
                    tmux_calls,
                )

                res4 = hook.handle_event(
                    {
                        "hookEventName": "Stop",
                        "conversationId": "conv-agy-1",
                        "terminationReason": "NO_TOOL_CALL",
                        "fullyIdle": False,
                        "continuationActive": True,
                    }
                )
                self.assertEqual(res4, {"decision": "stop"})
                self.assertIn(
                    ("set-option", "-t", "=webapp/auth:", "@desk", "working"),
                    tmux_calls,
                )

    def test_malformed_stdin_fails_open_cleanly(self):
        out = io.StringIO()
        with (
            mock.patch.object(sys_mod := __import__("sys"), "stdin", io.StringIO("{not json")),
            contextlib.redirect_stdout(out),
        ):
            _ = sys_mod
            rc = hook.main()
        self.assertEqual(rc, 0)
        self.assertEqual(json.loads(out.getvalue()), {})


class InitAndUninstallSafety(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.state = self.root / "state"
        self.bin_dir = self.home / ".local" / "bin"
        self.bin_dir.mkdir(parents=True)
        self.hooks_file = self.home / ".gemini" / "config" / "hooks.json"

    def _run_desk(self, argv: list[str]) -> tuple[int, str]:
        out = io.StringIO()
        env = {
            "HOME": str(self.home),
            "DESK_HOME": str(self.state),
            "DESK_AGY_HOOKS_FILE": str(self.hooks_file),
            "AGENT_DESK_BIN_DIR": str(self.bin_dir),
            "AGENT_DESK_HOME": str(self.home / ".local" / "share" / "agent-desk"),
        }
        with mock.patch.dict(os.environ, env), contextlib.redirect_stdout(out):
            rc = desk.main(argv)
        return rc, out.getvalue()

    def test_init_and_uninstall_preserve_existing_user_hooks_skills_and_unrelated_bins(self):
        # Pre-existing user hook in ~/.gemini/config/hooks.json.
        self.hooks_file.parent.mkdir(parents=True, exist_ok=True)
        user_hook = {
            "my-linter": {
                "PostToolUse": [
                    {
                        "matcher": "edit_file",
                        "hooks": [{"type": "command", "command": "./lint.sh"}],
                    }
                ]
            }
        }
        self.hooks_file.write_text(json.dumps(user_hook))

        # Pre-existing custom user skill (NOT installed by Desk).
        custom_skill = self.home / ".agents" / "skills" / "desk"
        custom_skill.mkdir(parents=True)
        (custom_skill / "SKILL.md").write_text("# My custom skill\n")

        # Symlink both a Desk binary and an unrelated tool in ~/.local/bin.
        (self.bin_dir / "desk").symlink_to(REPO / "bin" / "desk")
        (self.bin_dir / "desk-agy-hook").symlink_to(REPO / "bin" / "desk-agy-hook")
        other_target = self.root / "other-tool"
        other_target.write_text("#!/bin/sh\n")
        (self.bin_dir / "other-tool").symlink_to(other_target)

        # 1) desk init merges ONLY "agent-desk" into hooks.json and preserves custom skill.
        rc, _ = self._run_desk(["init", "--agy-hooks"])
        self.assertEqual(rc, 0)
        merged = json.loads(self.hooks_file.read_text())
        self.assertIn("my-linter", merged)
        self.assertIn("agent-desk", merged)
        self.assertEqual(merged["my-linter"], user_hook["my-linter"])
        self.assertEqual(
            (custom_skill / "SKILL.md").read_text(), "# My custom skill\n"
        )

        # 2) --dry-run changes NOTHING.
        rc, dry_out = self._run_desk(["uninstall", "--dry-run"])
        self.assertEqual(rc, 0)
        self.assertIn("[dry-run]", dry_out)
        self.assertIn("agent-desk", json.loads(self.hooks_file.read_text()))
        self.assertTrue((self.bin_dir / "desk").is_symlink())

        # 3) desk uninstall removes ONLY Desk's hook key & Desk's bin symlinks; preserves everything else!
        rc, _ = self._run_desk(["uninstall"])
        self.assertEqual(rc, 0)
        after = json.loads(self.hooks_file.read_text())
        self.assertEqual(after, user_hook)
        self.assertTrue((custom_skill / "SKILL.md").is_file())
        self.assertFalse((self.bin_dir / "desk").exists())
        self.assertFalse((self.bin_dir / "desk-agy-hook").exists())
        self.assertTrue((self.bin_dir / "other-tool").is_symlink())
        self.assertTrue((self.state / "config.json").is_file())

    def test_fresh_init_and_purge_uninstall_leaves_zero_desk_files_behind(self):
        proj = self.root / "myapp"
        proj.mkdir()
        # Simulate all 4 harnesses installed on this machine.
        (self.home / ".gemini" / "config").mkdir(parents=True)
        (self.home / ".codex").mkdir(parents=True)
        (self.home / ".config" / "opencode").mkdir(parents=True)

        rc, _ = self._run_desk(["init", "--agy-hooks", "--project", "myapp", str(proj)])
        self.assertEqual(rc, 0)
        self.assertTrue(self.hooks_file.is_file())
        self.assertTrue((self.home / ".agents" / "skills" / "desk" / "SKILL.md").is_file())
        all_links = [
            self.home / ".claude" / "skills" / "desk",
            self.home / ".gemini" / "config" / "skills" / "desk",
            self.home / ".codex" / "skills" / "desk",
            self.home / ".config" / "opencode" / "skills" / "desk",
        ]
        for link in all_links:
            self.assertTrue(link.is_symlink(), f"missing skill symlink: {link}")

        rc, _ = self._run_desk(["uninstall", "--purge"])
        self.assertEqual(rc, 0)
        self.assertFalse(self.hooks_file.exists())
        self.assertFalse((self.home / ".agents" / "skills" / "desk").exists())
        for link in all_links:
            self.assertFalse(link.exists() or link.is_symlink(), f"leftover symlink: {link}")
        self.assertFalse(self.state.exists())

    def test_start_exports_desk_stream_env_to_tmux_session(self):
        tmux_calls: list[tuple[str, ...]] = []

        def fake_tmux(*args: str, check: bool = True):
            tmux_calls.append(args)
            return subprocess.CompletedProcess(list(args), 0, stdout="%99\n", stderr="")

        entry = {
            "id": "acme/auth",
            "project": "acme",
            "stream": "auth",
            "dir": str(self.root),
            "history": [{"agent": "codex"}],
        }
        with (
            mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}),
            mock.patch.object(desk, "open_sessions", return_value={}),
            mock.patch.object(desk, "tmux", side_effect=fake_tmux),
        ):
            desk.start(entry, resume=False)

        new_sess = next(c for c in tmux_calls if c and c[0] == "new-session")
        self.assertIn("DESK_STREAM=acme/auth", new_sess)

    def test_malformed_existing_hooks_json_is_never_corrupted(self):
        self.hooks_file.parent.mkdir(parents=True, exist_ok=True)
        self.hooks_file.write_text("{broken json")
        rc, out = self._run_desk(["init", "--agy-hooks", "--no-skill"])
        self.assertEqual(rc, 0)
        self.assertIn("skipped", out)
        self.assertEqual(self.hooks_file.read_text(), "{broken json")

        rc, out2 = self._run_desk(["uninstall"])
        self.assertEqual(rc, 0)
        self.assertIn("skipped", out2)
        self.assertEqual(self.hooks_file.read_text(), "{broken json")

    def test_session_start_pins_agy_conversation_id_and_ignores_subagents(self):
        # Fresh agy stream starts with conversation=None (just like `desk new ... --agent agy`).
        desk.write_json(
            self.state / "streams.json",
            {
                "desk/help": {
                    "id": "desk/help",
                    "project": "desk",
                    "stream": "help",
                    "dir": str(self.root),
                    "history": [
                        {
                            "agent": "agy",
                            "launch": "first",
                            "conversation": None,
                            "started": 1000,
                            "ended": None,
                            "handoff": None,
                        }
                    ],
                },
                "billing/other": {
                    "id": "billing/other",
                    "project": "billing",
                    "stream": "other",
                    "dir": str(self.root / "other"),
                    "history": [
                        {
                            "agent": "agy",
                            "conversation": "claimed-by-other",
                            "started": 900,
                            "ended": None,
                            "handoff": None,
                        }
                    ],
                },
            },
        )
        agy_dir = self.root / "agy"
        agy_dir.mkdir()
        import sqlite3

        conn = sqlite3.connect(str(agy_dir / "conversation_summaries.db"))
        conn.execute(
            """CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                workspace_uris TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER
            )"""
        )
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('root-conv-1', ?, '', 0)",
            (json.dumps([f"file://{self.root}"]),),
        )
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('sub-conv-1', ?, 'root-conv-1', 1)",
            (json.dumps([f"file://{self.root}"]),),
        )
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('resumed-conv-2', ?, '', 0)",
            (json.dumps([f"file://{self.root}"]),),
        )
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('claimed-by-other', ?, '', 0)",
            (json.dumps([f"file://{self.root}"]),),
        )
        conn.commit()
        conn.close()
        (agy_dir / "brain" / "claimed-by-other").mkdir(parents=True)

        env = {
            "DESK_HOME": str(self.state),
            "DESK_AGY_HOME": str(agy_dir),
            "DESK_STREAM": "desk/help",
            "TMUX_PANE": "%77",
        }
        with (
            mock.patch.dict(os.environ, env, clear=False),
            mock.patch.object(hook, "tmux_run", return_value=subprocess.CompletedProcess([], 0, "", "")),
        ):
            # 1) SessionStart pins root conversation deterministically.
            res = hook.handle_event(
                {"hookEventName": "SessionStart", "conversationId": "root-conv-1"}
            )
            self.assertEqual(res, {})
            saved = desk.read_json(self.state / "streams.json")
            self.assertEqual(saved["desk/help"]["history"][-1]["conversation"], "root-conv-1")

            # 2) A subagent Stop event must NOT replace root-conv-1, must NOT mark the parent
            #    stream finished, and must NOT steal directives.
            tmux_calls: list[tuple[str, ...]] = []

            def record_tmux(*args: str):
                tmux_calls.append(args)
                return subprocess.CompletedProcess(list(args), 0, "", "")

            with (
                mock.patch.object(hook, "tmux_run", side_effect=record_tmux),
                mock.patch.object(hook, "fetch_directive", return_value="parent directive") as fetch_mock,
            ):
                # Subagent identified via SQLite parent_conversation_id:
                sub_res = hook.handle_event(
                    {"hookEventName": "Stop", "conversationId": "sub-conv-1", "fullyIdle": True}
                )
                self.assertEqual(sub_res, {"decision": "stop"})
                # Subagent identified via rootConversationId even before DB row is flushed:
                sub_res2 = hook.handle_event(
                    {
                        "hookEventName": "Stop",
                        "conversationId": "unflushed-sub-2",
                        "rootConversationId": "root-conv-1",
                        "fullyIdle": True,
                    }
                )
                self.assertEqual(sub_res2, {"decision": "stop"})
                fetch_mock.assert_not_called()
                self.assertFalse(
                    any("@desk" in call and "finished" in call for call in tmux_calls),
                    msg=f"subagent Stop must not mark parent finished: {tmux_calls}",
                )

                # If BOTH parent and subagent have active ask_question files, subagent's
                # PostToolUse or Stop clears ONLY subagent's file and preserves parent's
                # file AND keeps `@desk = "needs you"` (never downgrades to `working`!).
                hook.write_status("root-conv-1", {"state": "needs you: question", "stream": "desk/help"})
                hook.write_status("sub-conv-1", {"state": "needs you: question", "stream": "desk/help"})
                tmux_calls.clear()
                hook.handle_event(
                    {
                        "hookEventName": "PostToolUse",
                        "conversationId": "sub-conv-1",
                        "rootConversationId": "root-conv-1",
                        "toolCall": {"id": "t2", "name": "ask_question", "args": {}},
                    }
                )
                self.assertFalse(hook.status_file("sub-conv-1").exists())
                self.assertTrue(hook.status_file("root-conv-1").exists())
                self.assertFalse(
                    any("@desk" in call for call in tmux_calls),
                    msg=f"parent still waiting; must not overwrite @desk: {tmux_calls}",
                )

                hook.write_status("sub-conv-1", {"state": "needs you: question", "stream": "desk/help"})
                tmux_calls.clear()
                hook.handle_event(
                    {"hookEventName": "Stop", "conversationId": "sub-conv-1", "fullyIdle": True}
                )
                self.assertFalse(hook.status_file("sub-conv-1").exists())
                self.assertTrue(hook.status_file("root-conv-1").exists())
                self.assertFalse(
                    any("@desk" in call for call in tmux_calls),
                    msg=f"parent still waiting; subagent Stop must not overwrite @desk: {tmux_calls}",
                )

                # Once parent has NO remaining question file, subagent Stop (even an unflushed
                # subagent whose DB row isn't written yet!) clears its own status file and
                # sets `@desk = "working"` (never `finished`).
                hook.clear_status(["root-conv-1"])
                hook.write_status("unflushed-sub-q", {"state": "needs you: question", "stream": "desk/help"})
                tmux_calls.clear()
                hook.handle_event(
                    {
                        "hookEventName": "Stop",
                        "conversationId": "unflushed-sub-q",
                        "rootConversationId": "root-conv-1",
                        "fullyIdle": True,
                    }
                )
                self.assertFalse(hook.status_file("unflushed-sub-q").exists())
                self.assertIn(
                    ("set-option", "-t", "=desk/help:", "@desk", "working"),
                    tmux_calls,
                )
                self.assertFalse(
                    any("@desk" in call and "finished" in call for call in tmux_calls),
                )

                # Fallback resolve_context without DESK_STREAM/TMUX_PANE resolves via rootConversationId
                # AND via SQLite parent_conversation_id when rootConversationId is absent.
                with mock.patch.dict(os.environ, {"DESK_STREAM": "", "TMUX_PANE": ""}):
                    sid, sess, _pane, _auth = hook.resolve_context(
                        "unflushed-sub-q", root_conversation_id="root-conv-1"
                    )
                    self.assertEqual(sid, "desk/help")
                    self.assertEqual(sess, "desk/help")
                    sid2, sess2, _pane2, _auth2 = hook.resolve_context("sub-conv-1")
                    self.assertEqual(sid2, "desk/help")
                    self.assertEqual(sess2, "desk/help")

                # Parent Stop must NOT overwrite `@desk = "needs you"` when a subagent still
                # has an open ask_question status file on disk!
                hook.write_status("sub-conv-1", {"state": "needs you: question", "stream": "desk/help"})
                tmux_calls.clear()
                hook.handle_event(
                    {"hookEventName": "Stop", "conversationId": "root-conv-1", "fullyIdle": True}
                )
                self.assertTrue(hook.status_file("sub-conv-1").exists())
                self.assertFalse(
                    any("@desk" in call for call in tmux_calls),
                    msg=f"subagent still waiting; parent Stop must not overwrite @desk: {tmux_calls}",
                )
                hook.clear_status(["sub-conv-1"])

                # Unflushed subagent with existing brain/<id> dir still resolves root_from_event's
                # workspace guard instead of bypassing it with empty workspaces.
                other_root = self.root / "other"
                other_root.mkdir(exist_ok=True)
                (agy_dir / "brain" / "unflushed-other-sub").mkdir(parents=True, exist_ok=True)
                conn = sqlite3.connect(str(agy_dir / "conversation_summaries.db"))
                conn.execute(
                    "INSERT INTO conversation_summaries VALUES ('other-ws-root', ?, '', 0)",
                    (json.dumps([f"file://{other_root}"]),),
                )
                conn.commit()
                conn.close()
                desk.write_json(
                    self.state / "streams.json",
                    {
                        **desk.read_json(self.state / "streams.json"),
                        "desk/fresh": {
                            "id": "desk/fresh",
                            "project": "desk",
                            "stream": "fresh",
                            "dir": str(self.root),
                            "history": [{"agent": "agy", "conversation": None, "started": 1000}],
                        },
                    },
                )
                with mock.patch.dict(os.environ, {"DESK_STREAM": "desk/fresh"}):
                    hook.handle_event(
                        {
                            "hookEventName": "SessionStart",
                            "conversationId": "unflushed-other-sub",
                            "rootConversationId": "other-ws-root",
                        }
                    )
                fresh_saved = desk.read_json(self.state / "streams.json")["desk/fresh"]
                self.assertIsNone(fresh_saved["history"][-1]["conversation"])

            saved = desk.read_json(self.state / "streams.json")
            self.assertEqual(saved["desk/help"]["history"][-1]["conversation"], "root-conv-1")

            # 3) /resume or /clear to a new unclaimed top-level convo updates history cleanly.
            hook.handle_event(
                {"hookEventName": "SessionStart", "conversationId": "resumed-conv-2"}
            )
            saved = desk.read_json(self.state / "streams.json")
            self.assertEqual(saved["desk/help"]["history"][-1]["conversation"], "resumed-conv-2")
            self.assertNotEqual(desk.launch_key(saved["desk/help"]), "first")
            desk.check_owner(saved["desk/help"], {"owner": "desk/help", "launch": "first"})

            # 4) Must never steal a conversation already active on another stream.
            hook.handle_event(
                {"hookEventName": "SessionStart", "conversationId": "claimed-by-other"}
            )
            saved = desk.read_json(self.state / "streams.json")
            self.assertEqual(saved["desk/help"]["history"][-1]["conversation"], "resumed-conv-2")

            # 5) Ephemeral `/btw` side-question cascades (not in DB or brain/) must NEVER overwrite streams.json!
            hook.handle_event(
                {"hookEventName": "Stop", "conversationId": "ephemeral-btw-id", "fullyIdle": True}
            )
            saved = desk.read_json(self.state / "streams.json")
            self.assertEqual(saved["desk/help"]["history"][-1]["conversation"], "resumed-conv-2")

        # 5) desk init --agy-hooks registers SessionStart alongside PreToolUse/PostToolUse/Stop.
        rc, _ = self._run_desk(["init", "--agy-hooks", "--no-skill"])
        self.assertEqual(rc, 0)
        installed = json.loads(self.hooks_file.read_text())
        self.assertIn("SessionStart", installed["agent-desk"])

    def test_agy_like_agents_loads_custom_harness_and_survives_malformed_config(self):
        cfg = self.state / "config.json"
        desk.write_json(
            cfg,
            {
                "harnesses": {
                    "gui": {"binary": "agy-gui", "agy_like": True},
                    "other": {"binary": "claude-local", "claude_like": True},
                }
            },
        )
        with mock.patch.dict(os.environ, {"DESK_HOME": str(self.state)}):
            self.assertEqual(hook.agy_like_agents(), {"agy", "gui"})
            cfg.write_text("{corrupt json")
            self.assertEqual(hook.agy_like_agents(), {"agy"})


if __name__ == "__main__":
    unittest.main()
