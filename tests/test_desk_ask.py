"""The question hook: what it prints, and that it waits through Desk being away."""

import importlib.machinery
import importlib.util
import io
import json
import sys
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

_loader = importlib.machinery.SourceFileLoader(
    "desk_ask", str(Path(__file__).resolve().parent.parent / "bin" / "desk-ask")
)
_spec = importlib.util.spec_from_loader("desk_ask", _loader)
ask = importlib.util.module_from_spec(_spec)
_loader.exec_module(ask)

QUESTIONS = [
    {
        "question": "Merge now?",
        "header": "Merge",
        "multiSelect": False,
        "options": [
            {"label": "Yes", "description": ""},
            {"label": "No", "description": ""},
        ],
    }
]
EVENT = {"session_id": "s1", "tool_input": {"questions": QUESTIONS}}


def run(event, replies):
    """Run the hook on one event; `replies` are what Desk says to each request, in order."""
    calls = []

    def call(method, path, body=None, timeout=5):
        calls.append((method, path))
        reply = replies.pop(0)
        if isinstance(reply, Exception):
            raise reply
        return reply

    out = io.StringIO()
    with (
        mock.patch.object(ask, "call", call),
        mock.patch.object(sys, "stdin", io.StringIO(json.dumps(event))),
        mock.patch.object(sys, "stdout", out),
        mock.patch.object(ask.time, "sleep", lambda _seconds: None),
    ):
        code = ask.main()
    return code, out.getvalue(), calls


class Hook(unittest.TestCase):
    def test_an_answer_is_printed_the_way_claude_code_takes_it(self):
        code, out, _ = run(
            EVENT,
            [{"hold": True, "id": "r1"}, None, {"answers": {"Merge now?": "Yes"}}],
        )
        self.assertEqual(code, 0)
        self.assertEqual(
            json.loads(out)["hookSpecificOutput"],
            {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "updatedInput": {
                    "questions": QUESTIONS,
                    "answers": {"Merge now?": "Yes"},
                },
            },
        )

    def test_it_says_nothing_when_desk_does_not_hold_the_question(self):
        self.assertEqual(run(EVENT, [{"hold": False}])[:2], (0, ""))

    def test_it_says_nothing_when_desk_is_down_or_the_event_is_not_a_question(self):
        self.assertEqual(run(EVENT, [ConnectionRefusedError()])[:2], (0, ""))
        self.assertEqual(run({"tool_input": {}}, [])[:2], (0, ""))

    def test_it_keeps_waiting_while_desk_restarts(self):
        code, out, calls = run(
            EVENT,
            [
                {"hold": True, "id": "r1"},
                ConnectionRefusedError(),
                ConnectionRefusedError(),
                {"answers": {"Merge now?": "No"}},
            ],
        )
        self.assertEqual(code, 0)
        self.assertIn('"Merge now?": "No"', out)
        self.assertEqual(len(calls), 4)

    def test_it_says_nothing_when_desk_lets_go_or_forgot_the_question(self):
        self.assertEqual(
            run(EVENT, [{"hold": True, "id": "r1"}, {"gone": True}])[:2], (0, "")
        )
        forgot = urllib.error.HTTPError("u", 404, "Not Found", None, None)
        self.assertEqual(run(EVENT, [{"hold": True, "id": "r1"}, forgot])[:2], (0, ""))

    def test_it_tells_desk_when_it_gives_up_waiting(self):
        with mock.patch.object(ask, "HOLD_SECONDS", 0):
            code, out, calls = run(EVENT, [{"hold": True, "id": "r1"}, None])
        self.assertEqual((code, out), (0, ""))
        self.assertEqual(calls[-1], ("POST", "/hooks/claude/question/r1/gone"))

    def test_it_notifies_gone_when_parent_process_disappears(self):
        ppids = iter([1000, 1])
        with mock.patch.object(ask.os, "getppid", side_effect=lambda: next(ppids)):
            code, out, calls = run(EVENT, [{"hold": True, "id": "r1"}, None])
        self.assertEqual((code, out), (0, ""))
        self.assertEqual(calls, [("POST", "/hooks/claude/question"), ("POST", "/hooks/claude/question/r1/gone")])

    def test_it_notifies_gone_when_cancelled_by_signal(self):
        calls = []

        def fake_call(method, path, body=None, timeout=5):
            calls.append((method, path))
            if method == "POST" and path == "/hooks/claude/question":
                return {"hold": True, "id": "r1"}
            if method == "GET":
                ask.os.kill(ask.os.getpid(), ask.signal.SIGTERM)
            return None

        out = io.StringIO()
        with (
            mock.patch.object(ask, "call", fake_call),
            mock.patch.object(sys, "stdin", io.StringIO(json.dumps(EVENT))),
            mock.patch.object(sys, "stdout", out),
        ):
            code = ask.main()
        self.assertEqual((code, out.getvalue()), (0, ""))
        self.assertEqual(calls[-1], ("POST", "/hooks/claude/question/r1/gone"))


if __name__ == "__main__":
    unittest.main()
