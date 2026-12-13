"""Driving a stream from the phone: single keys, the screen as it is, and a window fitted to the phone and
handed back to the desk. Runs a private tmux server (DESK_TMUX_SOCKET)."""

import contextlib
import fcntl
import importlib.machinery
import importlib.util
import io
import json
import os
import pty
import select
import shutil
import signal
import struct
import subprocess
import tempfile
import termios
import time
import unittest
from pathlib import Path
from unittest import mock

_loader = importlib.machinery.SourceFileLoader(
    "desk", str(Path(__file__).resolve().parent.parent / "bin" / "desk")
)
_spec = importlib.util.spec_from_loader("desk", _loader)
desk = importlib.util.module_from_spec(_spec)
_loader.exec_module(desk)

# BSD and GNU cat both support -t for tabs. Flush each key even without a newline.
ECHO_KEYS = "stty raw -echo; exec cat -uvt"
# An agent stand-in: a menu in colour, then every key it is sent.
RAW_AGENT = (
    "printf 'Would you like to proceed?\\n\\033[38;5;80m1. Yes\\033[0m\\n2. No\\n'; "
    + ECHO_KEYS
)
# One that fills its history first: 100 numbered lines.
now = time.time


def five_minutes_on():
    """Long enough for a desk terminal to count as quiet."""
    return now() + 301


LONG_AGENT = """awk 'BEGIN {for (i=1; i<=100; i++) print "line", i}'; """ + ECHO_KEYS


@unittest.skipUnless(shutil.which("tmux"), "needs tmux")
class Remote(unittest.TestCase):
    agent = RAW_AGENT

    def setUp(self):
        self.home = tempfile.TemporaryDirectory()
        (Path(self.home.name) / ".hushlogin").touch()
        patches = [
            mock.patch.dict(
                os.environ,
                {
                    "DESK_TMUX_SOCKET": f"desk-remote-{os.getpid()}",
                    "DESK_HOME": self.home.name,
                    "HOME": self.home.name,
                    # tmux's own hooks (desk.conf) must not reach a Desk that is really running
                    "DESK_URL": "http://127.0.0.1:9",
                    "SHELL": "/bin/bash",
                },
            ),
            mock.patch.object(
                desk, "agent_command", return_value=["sh", "-c", self.agent]
            ),
            mock.patch.object(desk, "tell_desk", lambda path, body: True),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        self.addCleanup(self.home.cleanup)
        self.addCleanup(lambda: desk.tmux("kill-server", check=False))
        self.entry = {
            "id": "t/a",
            "project": "t",
            "stream": "a",
            "dir": self.home.name,
            "history": [desk.segment("claude", "s1")],
        }
        desk.write_json(desk.registry_file(), {"t/a": self.entry})
        desk.start(self.entry, resume=False)
        # desk.conf has tmux run the `desk` on the PATH when a terminal attaches; these tests call it themselves
        for hook in ("client-attached", "client-session-changed"):
            desk.tmux("set-hook", "-gu", hook)
        self.pane = desk.open_sessions()["t/a"]["pane"]
        self.until(lambda: self.shown().strip() != "")

    def shown(self):
        return desk.tmux("capture-pane", "-p", "-t", self.pane, check=False).stdout

    def until(self, ready, seconds=5):
        deadline = time.monotonic() + seconds
        while not ready():
            if time.monotonic() > deadline:
                self.fail(f"timed out; the pane shows:\n{self.shown()}")
            time.sleep(0.05)

    def run_desk(self, *argv):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = desk.main(list(argv))
        return code, out.getvalue()

    def window(self, what):
        return desk.tmux("display-message", "-p", "-t", self.pane, what).stdout.strip()

    def size(self):
        return self.window("#{window_width}x#{window_height}")

    def desk_terminal(self, cols=120, rows=30):
        """A terminal at the desk showing the stream: a real tmux client on a pty."""
        pid, fd = pty.fork()
        if pid == 0:
            os.environ["TERM"] = "xterm-256color"
            os.execvp(
                "tmux",
                ["tmux", "-L", os.environ["DESK_TMUX_SOCKET"], "attach", "-t", "=t/a"],
            )
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

        def close():
            with contextlib.suppress(OSError):
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
                os.close(fd)

        self.addCleanup(close)
        self.until(lambda: self.window("#{session_attached}") == "1")
        self.drain(fd)
        return fd

    def drain(self, fd, seconds=0.3):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if select.select([fd], [], [], 0.05)[0]:
                with contextlib.suppress(OSError):
                    os.read(fd, 65536)


class Keys(Remote):
    def test_named_keys_reach_the_agent_in_order(self):
        code, said = self.run_desk(
            "key", "t/a", "esc", "tab", "shift-tab", "ctrl-c", "2", "y"
        )
        self.assertEqual(
            (code, said.strip()), (0, "pressed esc tab shift-tab ctrl-c 2 y on t/a")
        )
        self.until(lambda: "^[^I^[[Z^C2y" in self.shown())

    def test_arrows_enter_and_the_rest_are_keys_too(self):
        self.run_desk("key", "t/a", "enter", "backspace", "space", "ctrl-d", "ctrl-o")
        self.until(lambda: "^M^? ^D^O" in self.shown())
        self.run_desk("key", "t/a", "up", "down", "left", "right")
        self.until(lambda: self.shown().count("^[") >= 4)

    def test_the_keys_an_agent_scrolls_its_own_screen_with_are_listed(self):
        for key in ("pageup", "pagedown", "ctrl-home", "ctrl-end"):
            self.assertEqual(self.run_desk("key", "t/a", key)[0], 0, key)

    def test_anything_that_is_not_a_listed_key_is_refused_and_nothing_is_typed(self):
        before = self.shown()
        for bad in ("rm -rf /", "C-c", "ctrl-z", "F1", "yes", ""):
            code, said = self.run_desk("key", "t/a", "y", bad)
            self.assertEqual(code, 1, bad)
            self.assertIn("is not a key Desk presses", said)
        time.sleep(0.3)
        self.assertEqual(self.shown(), before)

    def test_a_choice_is_typed_only_while_its_menu_is_on_screen(self):
        code, said = self.run_desk("key", "t/a", "1", "--expect", "like to proceed?")
        self.assertEqual(code, 0, said)
        self.until(lambda: self.shown().rstrip().endswith("1"))

        before = self.shown()
        code, said = self.run_desk("key", "t/a", "2", "--expect", "Ready to submit")
        self.assertEqual(code, 1)
        self.assertIn("t/a is not showing that any more", said)
        time.sleep(0.3)
        self.assertEqual(self.shown(), before)

    def test_a_pane_left_scrolled_back_at_the_desk_still_gets_the_key(self):
        desk.tmux("copy-mode", "-t", self.pane)
        self.assertEqual(self.window("#{pane_in_mode}"), "1")
        self.run_desk("key", "t/a", "y")
        self.until(lambda: self.shown().rstrip().endswith("y"))
        self.assertEqual(self.window("#{pane_in_mode}"), "0")

    def test_a_stream_that_is_not_open_says_so(self):
        desk.tmux("kill-session", "-t", "=t/a")
        code, said = self.run_desk("key", "t/a", "y")
        self.assertEqual((code, said.strip()), (1, "desk: t/a is not open"))


class Screen(Remote):
    def test_it_is_the_screen_as_it_stands_with_its_colours_and_size(self):
        code, said = self.run_desk("screen", "t/a")
        self.assertEqual(code, 0, said)
        screen = json.loads(said)
        self.assertEqual(screen["stream"], "t/a")
        self.assertEqual((screen["cols"], screen["rows"]), (200, 50))
        self.assertIn("\x1b[38;5;80m1. Yes", screen["text"])
        self.assertTrue(screen["text"].startswith("Would you like to proceed?\n"))
        self.assertEqual(len(screen["text"].split("\n")), 50)
        self.assertEqual(screen["cursor"], {"x": 0, "y": 3})
        self.assertIs(screen["alt"], False)
        self.assertIs(screen["fitted"], False)
        self.assertIs(screen["attached"], False)

    def test_a_full_screen_agent_is_told_apart(self):
        desk.tmux("kill-session", "-t", "=t/a")
        with mock.patch.object(
            desk,
            "agent_command",
            return_value=["sh", "-c", "printf '\\033[?1049hfull'; exec cat"],
        ):
            desk.start(self.entry, resume=False)
        self.pane = desk.open_sessions()["t/a"]["pane"]
        self.until(lambda: "full" in self.shown())
        screen = json.loads(self.run_desk("screen", "t/a")[1])
        self.assertIs(screen["alt"], True)
        self.assertEqual(screen["history"], 0)


class Scrollback(Remote):
    agent = LONG_AGENT

    def setUp(self):
        super().setUp()
        self.until(lambda: "line 100" in self.shown())
        self.run_desk("fit", "t/a", "--cols", "56", "--rows", "10")
        self.until(lambda: self.size() == "56x10")

    def history(self, *args):
        code, said = self.run_desk("history", "t/a", *args)
        self.assertEqual(code, 0, said)
        return json.loads(said)

    def test_the_lines_just_above_the_screen_come_first(self):
        live = json.loads(self.run_desk("screen", "t/a")[1])
        top_of_screen = int(live["text"].split("\n")[0].split()[1])

        older = self.history("--lines", "20")

        lines = older["text"].split("\n")
        self.assertEqual(len(lines), 20)
        self.assertEqual(lines[-1], f"line {top_of_screen - 1}")
        self.assertEqual(lines[0], f"line {top_of_screen - 20}")
        self.assertEqual(older["history"], live["history"])
        self.assertEqual(older["to"], older["history"])
        self.assertEqual(older["from"], older["history"] - 20)

    def test_older_pages_follow_on_from_where_the_last_one_began(self):
        first = self.history("--lines", "20")
        second = self.history("--lines", "20", "--before", str(first["from"]))

        self.assertEqual(second["to"], first["from"])
        last_of_second = int(second["text"].split("\n")[-1].split()[1])
        first_of_first = int(first["text"].split("\n")[0].split()[1])
        self.assertEqual(last_of_second, first_of_first - 1)

    def test_the_first_page_ends_at_the_first_line_and_then_there_is_nothing(self):
        everything = self.history("--lines", "100000")
        self.assertEqual(everything["from"], 0)
        self.assertEqual(everything["text"].split("\n")[0], "line 1")

        nothing = self.history("--before", "0")
        self.assertEqual((nothing["from"], nothing["to"], nothing["text"]), (0, 0, ""))

    def test_a_page_keeps_its_colours(self):
        desk.tmux("send-keys", "-t", self.pane, "-l", "x")
        older = self.history("--lines", "5")
        self.assertNotIn("\x1b[?", older["text"])
        self.assertEqual(len(older["text"].split("\n")), 5)


class Fit(Remote):
    def test_a_stream_nobody_is_looking_at_is_fitted_to_the_phone(self):
        code, said = self.run_desk("fit", "t/a", "--cols", "56", "--rows", "48")
        self.assertEqual((code, said.strip()), (0, "fitted t/a to 56x48"))
        self.assertEqual(self.size(), "56x48")
        screen = json.loads(self.run_desk("screen", "t/a")[1])
        self.assertEqual((screen["cols"], screen["rows"]), (56, 48))
        self.assertIs(screen["fitted"], True)

    def test_sizes_no_screen_has_are_refused(self):
        for cols, rows in (("5", "40"), ("56", "2"), ("900", "40"), ("56", "900")):
            code, said = self.run_desk("fit", "t/a", "--cols", cols, "--rows", rows)
            self.assertEqual(code, 1)
            self.assertIn("is not a screen's size", said)
        self.assertEqual(self.size(), "200x50")

    def test_restore_gives_the_window_back(self):
        self.run_desk("fit", "t/a", "--cols", "56", "--rows", "48")
        code, said = self.run_desk("fit", "t/a", "--restore")
        self.assertEqual((code, said.strip()), (0, "t/a is back to the desk's size"))
        self.assertEqual(self.window("#{window-size}"), "latest")
        self.assertIs(json.loads(self.run_desk("screen", "t/a")[1])["fitted"], False)

    def test_a_stream_being_typed_into_at_the_desk_is_left_alone_unless_told(self):
        fd = self.desk_terminal()
        os.write(fd, b"k")
        self.drain(fd)
        wide = self.size()

        code, said = self.run_desk("fit", "t/a", "--cols", "56", "--rows", "48")
        self.assertEqual(code, 1)
        self.assertIn("a desk terminal is using t/a", said)
        self.assertEqual(self.size(), wide)
        screen = json.loads(self.run_desk("screen", "t/a")[1])
        self.assertIs(screen["attached"], True)
        self.assertIs(screen["desk_busy"], True)

        code, said = self.run_desk(
            "fit", "t/a", "--cols", "56", "--rows", "48", "--force"
        )
        self.assertEqual(code, 0, said)
        self.assertEqual(self.size(), "56x48")

    def test_a_desk_terminal_left_open_but_quiet_does_not_hold_the_window(self):
        self.desk_terminal()
        with mock.patch.object(desk.time, "time", five_minutes_on):
            code, said = self.run_desk("fit", "t/a", "--cols", "56", "--rows", "48")
        self.assertEqual(code, 0, said)
        self.assertEqual(self.size(), "56x48")

    def test_keys_from_the_phone_do_not_hand_the_window_back(self):
        self.run_desk("fit", "t/a", "--cols", "56", "--rows", "48")
        time.sleep(1.1)
        self.run_desk("key", "t/a", "y")
        self.run_desk("ls", "--json")
        self.assertEqual(self.size(), "56x48")

    def test_typing_at_the_desk_hands_the_window_back_at_the_next_reading(self):
        fd = self.desk_terminal()
        with mock.patch.object(desk.time, "time", five_minutes_on):
            self.run_desk("fit", "t/a", "--cols", "56", "--rows", "48")
        # Undo the simulated future time using tmux's actual activity clock.
        # Its seconds can lag the host clock near a second boundary.
        fitted = desk.open_sessions()["t/a"]["touched_at"]
        self.assertIsInstance(fitted, int)
        desk.tmux("set-option", "-w", "-t", self.pane, desk.FIT_MARK, str(fitted))
        self.run_desk("ls", "--json")
        self.assertEqual(self.size(), "56x48", "still quiet at the desk")

        self.until(lambda: int(now()) >= fitted + 2)
        os.write(fd, b"k")
        self.drain(fd)
        # tmux has taken the key in once its clock for the stream has moved
        self.until(lambda: desk.open_sessions()["t/a"]["touched_at"] > fitted)
        self.run_desk("ls", "--json")

        self.assertEqual(self.size(), "120x29")
        self.assertEqual(self.window("#{window-size}"), "latest")
        self.assertIs(json.loads(self.run_desk("screen", "t/a")[1])["fitted"], False)

    def test_switching_to_the_stream_at_the_desk_hands_it_back_at_once(self):
        self.run_desk("fit", "t/a", "--cols", "56", "--rows", "48")
        self.desk_terminal()
        self.assertEqual(self.size(), "56x48", "tmux keeps a fitted window as it is")

        self.run_desk("seen", "t/a")

        self.assertEqual(self.size(), "120x29")
        self.assertEqual(self.window("#{window-size}"), "latest")


class Remove(Remote):
    def test_an_open_stream_is_not_forgotten_unless_its_agent_is_stopped_too(self):
        code, said = self.run_desk("rm", "t/a")
        self.assertEqual(code, 1)
        self.assertIn("t/a is open", said)
        self.assertIn("t/a", desk.read_json(desk.registry_file()))

        code, said = self.run_desk("rm", "t/a", "--park")
        self.assertEqual(
            (code, said.strip()),
            (0, "t/a removed from desk; its conversation and files are untouched"),
        )
        self.assertNotIn("t/a", desk.open_sessions())
        self.assertEqual(desk.read_json(desk.registry_file()), {})

    def test_tmux_names_the_stream_by_its_session(self):
        entry = dict(self.entry, id="t/release-8.3.0", stream="release-8.3.0")
        desk.write_json(desk.registry_file(), {"t/a": self.entry, entry["id"]: entry})
        desk.start(entry, resume=False)
        self.assertIn("t/release-8_3_0", desk.open_sessions())

        code, said = self.run_desk("rm", "t/release-8_3_0", "--park")

        self.assertEqual(code, 0, said)
        self.assertEqual(list(desk.read_json(desk.registry_file())), ["t/a"])
        self.assertNotIn("t/release-8_3_0", desk.open_sessions())

    def test_a_stream_that_is_not_one_says_so(self):
        code, said = self.run_desk("rm", "nothing", "--park")
        self.assertEqual((code, said.strip()), (1, "desk: no stream 'nothing'"))


class OutsideDesk(Remote):
    """A Claude running outside desk, in a terminal tab, beside the desk stream t/a."""

    def setUp(self):
        super().setUp()
        self.tab = subprocess.Popen(["sleep", "300"], stdin=subprocess.DEVNULL)
        self.addCleanup(self.tab.wait)
        self.addCleanup(self.tab.kill)
        self.agents = {
            "9f8e7d6c-tab": {
                "pid": self.tab.pid,
                "kind": "interactive",
                "status": "idle",
                "name": "a tab",
            }
        }
        patch = mock.patch.object(desk, "claude_agents", lambda: self.agents)
        patch.start()
        self.addCleanup(patch.stop)


class End(OutsideDesk):
    """Desk can stop it. Its conversation stays on disk."""

    def test_it_is_stopped_and_its_conversation_is_left_alone(self):
        code, said = self.run_desk("end", "9f8e7d6c")
        self.assertEqual(
            (code, said.strip()),
            (0, "ended a tab; its conversation is kept: claude --resume 9f8e7d6c-tab"),
        )
        self.assertIsNotNone(self.tab.wait(timeout=5))

    def test_one_that_is_working_is_left_alone_unless_told(self):
        self.agents["9f8e7d6c-tab"]["status"] = "busy"
        code, said = self.run_desk("end", "a tab")
        self.assertEqual(code, 1)
        self.assertIn("a tab is working", said)
        self.assertIsNone(self.tab.poll())

        self.assertEqual(self.run_desk("end", "a tab", "--now")[0], 0)
        self.assertIsNotNone(self.tab.wait(timeout=5))

    def test_a_desk_stream_is_removed_another_way_and_a_stranger_is_refused(self):
        code, said = self.run_desk("end", "t/a")
        self.assertEqual(code, 1)
        self.assertIn("t/a is a desk stream: desk rm t/a --park", said)
        # By its conversation's id too: a stream's own agent is not ended or moved as if it were a tab.
        self.agents["s1"] = dict(self.agents["9f8e7d6c-tab"], name="t/a")
        for command in (("end", "s1"), ("move", "s1", "t", "again")):
            code, said = self.run_desk(*command)
            self.assertEqual(code, 1, command)
            self.assertIn("t/a is a desk stream: desk rm t/a --park", said)
        self.assertIsNone(self.tab.poll())
        code, said = self.run_desk("end", "nobody")
        self.assertEqual(
            (code, said.strip()),
            (1, "desk: no Claude session 'nobody' is running outside desk"),
        )


class Move(OutsideDesk):
    """A Claude in a terminal tab is moved into desk: stopped there, its conversation opened as a stream."""

    def setUp(self):
        super().setUp()
        desk.write_json(desk.config_file(), {"t": self.home.name})
        patches = [
            mock.patch.object(desk, "has_conversation", lambda session: True),
            mock.patch.object(desk, "conversation_folder", lambda session: None),
            mock.patch.object(desk, "transcript_of", lambda session: None),
            mock.patch.object(
                desk, "title_of", lambda path: "Paper bots after 15 days"
            ),
        ]
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)

    def test_it_is_stopped_in_its_tab_and_runs_on_as_a_stream(self):
        code, said = self.run_desk("move", "9f8e7d6c", "t", "bots")

        self.assertEqual(code, 0, said)
        self.assertIn(
            "t/bots is running (claude) with its conversation, moved from its terminal", said
        )
        self.assertIsNotNone(self.tab.wait(timeout=5))
        self.assertIn("t/bots", desk.open_sessions())
        entry = desk.read_json(desk.registry_file())["t/bots"]
        self.assertEqual(entry["history"][0]["conversation"], "9f8e7d6c-tab")
        # macOS can spell this same project as /var/... or /private/var/...
        self.assertTrue(Path(entry["dir"]).is_absolute())
        self.assertTrue(Path(entry["dir"]).samefile(self.home.name))

    def test_without_a_name_the_stream_is_named_after_its_title(self):
        code, said = self.run_desk("move", "a tab", "t")
        self.assertEqual(code, 0, said)
        self.assertIn(
            "t/paper-bots-after-15-days", desk.read_json(desk.registry_file())
        )

    def test_whatever_would_refuse_is_said_before_it_is_stopped(self):
        for argv, why in (
            (("move", "a tab", "nowhere", "bots"), "no project 'nowhere'"),
            (("move", "a tab", "t", "a"), "t/a exists"),
            (("move", "a tab", "t", "Bad Name"), "Bad Name"),
            (("move", "nobody", "t", "bots"), "no Claude session 'nobody'"),
        ):
            code, said = self.run_desk(*argv)
            self.assertEqual(code, 1, argv)
            self.assertIn(why, said)
        self.agents["9f8e7d6c-tab"]["status"] = "busy"
        code, said = self.run_desk("move", "a tab", "t", "bots")
        self.assertEqual(code, 1)
        self.assertIn("a tab is working", said)
        self.assertIsNone(self.tab.poll(), "it is still running in its tab")
        self.assertEqual(list(desk.read_json(desk.registry_file())), ["t/a"])

    def test_a_saved_conversation_that_is_not_running_is_adopted_as_before(self):
        self.tab.kill()
        self.tab.wait()
        with mock.patch.object(desk, "saved_conversations", lambda: ["9f8e7d6c-tab"]):
            code, said = self.run_desk("adopt", "9f8e7d6c", "t", "kept")
        self.assertEqual(code, 0, said)
        self.assertIn("t/kept", desk.open_sessions())

    def test_one_still_open_in_a_terminal_is_not_adopted_from_under_him(self):
        with mock.patch.object(desk, "saved_conversations", lambda: ["9f8e7d6c-tab"]):
            code, said = self.run_desk("adopt", "9f8e7d6c", "t", "kept")
        self.assertEqual(code, 1)
        self.assertIn("still open in a terminal", said)
        self.assertIn("desk move 9f8e7d6c t kept", said)


if __name__ == "__main__":
    unittest.main()
