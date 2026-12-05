"""The Stop hook: it passes a directive on, and says nothing otherwise."""

import importlib.machinery
import importlib.util
import io
import json
import sys
import unittest
from pathlib import Path
from unittest import mock

_loader = importlib.machinery.SourceFileLoader(
    "desk_stop", str(Path(__file__).resolve().parent.parent / "bin" / "desk-stop")
)
_spec = importlib.util.spec_from_loader("desk_stop", _loader)
stop = importlib.util.module_from_spec(_spec)
_loader.exec_module(stop)


def run(reply):
    sent = {}

    def urlopen(request, timeout):
        sent.update(json.loads(request.data))
        if isinstance(reply, Exception):
            raise reply
        response = mock.MagicMock()
        response.__enter__.return_value.read.return_value = json.dumps(reply).encode()
        return response

    out = io.StringIO()
    with (
        mock.patch.object(stop.urllib.request, "urlopen", urlopen),
        mock.patch.object(sys, "stdin", io.StringIO(json.dumps({"session_id": "s1"}))),
        mock.patch.object(sys, "stdout", out),
    ):
        code = stop.main()
    return code, out.getvalue(), sent


class Hook(unittest.TestCase):
    def test_a_directive_keeps_the_agent_going_with_it(self):
        code, out, sent = run({"directive": "Commit what you have."})
        self.assertEqual(code, 0)
        self.assertEqual(sent, {"session_id": "s1"})
        self.assertEqual(
            json.loads(out),
            {
                "hookSpecificOutput": {
                    "hookEventName": "Stop",
                    "additionalContext": "Commit what you have.",
                }
            },
        )

    def test_it_says_nothing_when_there_is_no_directive_or_desk_is_down(self):
        self.assertEqual(run({})[:2], (0, ""))
        self.assertEqual(run(ConnectionRefusedError())[:2], (0, ""))


if __name__ == "__main__":
    unittest.main()
