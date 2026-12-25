"""Desk's tool server for agents: what it offers and what it passes on."""

import importlib.machinery
import importlib.util
import io
import os
import unittest
from pathlib import Path
from unittest import mock

_loader = importlib.machinery.SourceFileLoader(
    "desk_mcp", str(Path(__file__).resolve().parent.parent / "bin" / "desk-mcp")
)
_spec = importlib.util.spec_from_loader("desk_mcp", _loader)
mcp = importlib.util.module_from_spec(_spec)
_loader.exec_module(mcp)


def ask(method, params=None, **more):
    return mcp.answer(
        {"jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}} | more
    )


class Server(unittest.TestCase):
    def test_it_introduces_itself_and_says_when_to_use_it(self):
        result = ask("initialize", {"protocolVersion": "2025-06-18"})["result"]
        self.assertEqual(result["protocolVersion"], "2025-06-18")
        self.assertIn("tools", result["capabilities"])
        self.assertIn("errand", result["instructions"])

    def test_it_offers_errand_ready_done_and_open_terminal(self):
        tools = {tool["name"]: tool for tool in ask("tools/list")["result"]["tools"]}
        self.assertEqual(list(tools), ["errand", "ready", "done", "open_terminal"])
        for name in ("errand", "ready"):
            self.assertEqual(tools[name]["inputSchema"]["required"], ["title", "why"])
        self.assertEqual(tools["done"]["inputSchema"]["required"], ["id"])
        self.assertEqual(tools["open_terminal"]["inputSchema"]["required"], ["note"])

    def test_a_notification_gets_no_reply_and_an_unknown_method_an_error(self):
        self.assertIsNone(
            mcp.answer({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        self.assertEqual(ask("resources/list")["error"]["code"], -32601)
        self.assertEqual(ask("ping")["result"], {})

    def test_a_filing_goes_to_the_right_lane_with_the_processes_above_it(self):
        sent = {}

        def urlopen(request, timeout):
            sent.update(mcp.json.loads(request.data), url=request.full_url)
            return mock.MagicMock()

        with mock.patch.object(mcp.urllib.request, "urlopen", urlopen):
            given = {
                "title": "Give webapp a test login",
                "why": "Agents cannot check anything signed in.",
                "minutes": 5,
            }
            result = ask("tools/call", {"name": "errand", "arguments": given})["result"]
            ask(
                "tools/call", {"name": "ready", "arguments": {"title": "t", "why": "w"}}
            )

        self.assertFalse(result["isError"])
        self.assertTrue(sent["url"].endswith("/hooks/claude/errand"))
        self.assertEqual(sent["lane"], "land")
        self.assertIn(os.getppid(), sent["pids"])

    def test_it_says_so_when_something_is_missing_or_desk_is_down(self):
        missing = ask("tools/call", {"name": "errand", "arguments": {"title": "x"}})[
            "result"
        ]
        self.assertTrue(missing["isError"])

        with mock.patch.object(
            mcp.urllib.request, "urlopen", side_effect=ConnectionRefusedError()
        ):
            down = ask(
                "tools/call",
                {"name": "errand", "arguments": {"title": "x", "why": "y"}},
            )["result"]
        self.assertTrue(down["isError"])
        self.assertIn("could not be reached", down["content"][0]["text"])

    def test_done_reports_the_directive_with_the_processes_above_it(self):
        sent = {}

        def urlopen(request, timeout):
            sent.update(mcp.json.loads(request.data), url=request.full_url)
            return mock.MagicMock()

        with mock.patch.object(mcp.urllib.request, "urlopen", urlopen):
            result = ask(
                "tools/call",
                {
                    "name": "done",
                    "arguments": {"id": "1a2b3c4d", "note": "Tests pass."},
                },
            )["result"]

        self.assertFalse(result["isError"])
        self.assertTrue(sent["url"].endswith("/hooks/claude/done"))
        self.assertEqual((sent["id"], sent["note"]), ("1a2b3c4d", "Tests pass."))
        self.assertIn(os.getppid(), sent["pids"])
        self.assertIn("done", ask("initialize")["result"]["instructions"])

    def test_done_passes_on_desk_s_refusal_and_needs_an_id(self):
        refusal = mcp.urllib.error.HTTPError(
            "http://desk/hooks/claude/done",
            422,
            "x",
            {},
            io.BytesIO(b'{"error": "No open directive 1a2b3c4d for t/a."}'),
        )
        with mock.patch.object(mcp.urllib.request, "urlopen", side_effect=refusal):
            result = ask(
                "tools/call", {"name": "done", "arguments": {"id": "1a2b3c4d"}}
            )["result"]
        self.assertTrue(result["isError"])
        self.assertIn("No open directive 1a2b3c4d", result["content"][0]["text"])
        self.assertTrue(
            ask("tools/call", {"name": "done", "arguments": {}})["result"]["isError"]
        )

    def test_open_terminal_delegates_to_desk_shell_and_requires_note(self):
        missing = ask("tools/call", {"name": "open_terminal", "arguments": {}})["result"]
        self.assertTrue(missing["isError"])

        fake_run = mock.MagicMock(
            returncode=0,
            stdout="opened companion shell in desk TUI for p/dev\n",
            stderr="",
        )
        with mock.patch.object(mcp.subprocess, "run", return_value=fake_run) as run_mock:
            result = ask(
                "tools/call",
                {
                    "name": "open_terminal",
                    "arguments": {
                        "note": "Restart nginx",
                        "cmd": "sudo systemctl restart nginx",
                        "stream": "p/dev",
                    },
                },
            )["result"]
        self.assertFalse(result["isError"])
        self.assertIn("opened companion shell", result["content"][0]["text"])
        argv = run_mock.call_args[0][0]
        self.assertEqual(
            argv[1:],
            [
                "shell",
                "--note=Restart nginx",
                "--cmd=sudo systemctl restart nginx",
                "--",
                "p/dev",
            ],
        )

        # Flag injection via `stream` (e.g. "--run" or "--clear") must be refused!
        with mock.patch.object(mcp.subprocess, "run", return_value=fake_run) as run_mock_inj:
            injected = ask(
                "tools/call",
                {
                    "name": "open_terminal",
                    "arguments": {
                        "stream": "--run",
                        "note": "Check",
                        "cmd": "whoami",
                        "on_done": True,
                    },
                },
            )["result"]
        self.assertTrue(injected["isError"])
        run_mock_inj.assert_not_called()

        with mock.patch.object(mcp.subprocess, "run", return_value=fake_run) as run_mock2:
            result2 = ask(
                "tools/call",
                {
                    "name": "open_terminal",
                    "arguments": {
                        "note": "Save token",
                        "cmd": "my-auth-cli",
                        "expect": "Accepted|OK",
                        "on_done": True,
                        "windows": True,
                        "close": True,
                        "run": True,
                    },
                },
            )["result"]
        self.assertFalse(result2["isError"])
        # open_terminal stays strictly staging-only (must NOT forward `run`!)
        self.assertEqual(
            run_mock2.call_args[0][0][1:],
            [
                "shell",
                "--note=Save token",
                "--cmd=my-auth-cli",
                "--expect=Accepted|OK",
                "--on-done",
                "--windows",
                "--close",
            ],
        )
        tools = {t["name"]: t for t in ask("tools/list")["result"]["tools"]}
        self.assertNotIn("run", tools["open_terminal"]["inputSchema"]["properties"])


if __name__ == "__main__":
    unittest.main()
