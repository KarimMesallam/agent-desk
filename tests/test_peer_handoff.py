"""Closed, hermetic end-to-end tests for cross-stream handoff --reply/--ask, desk reply, and hop <= 2 guards.

Runs against an isolated DESK_HOME temp directory and a local ephemeral HTTP server standing in for
Phoenix's /api/cockpit/directive endpoint — touches zero live streams, zero live tmux, zero prod DB.
"""

from __future__ import annotations

import http.server
import json
import os
import stat
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest

DESK_BIN = Path(__file__).resolve().parent.parent / "bin" / "desk"
HANDOFF_BIN = Path(__file__).resolve().parent.parent / "skills" / "desk" / "scripts" / "handoff"


class _MockCockpitServer:
    def __init__(self) -> None:
        self.received: list[dict] = []
        self.streams: list[dict] = [
            {"id": "proj/alpha", "state_label": "Working"},
            {"id": "proj/beta", "state_label": "Working"},
        ]
        server_ref = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                if self.path == "/api/cockpit/snapshot":
                    body = json.dumps({"streams": server_ref.streams}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.end_headers()
                    self.wfile.write(body)
                else:
                    self.send_response(404)
                    self.end_headers()

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(length).decode("utf-8") or "{}")
                if self.path == "/api/cockpit/directive":
                    if payload.get("peer") and payload.get("mode") == "now":
                        body = json.dumps({"error": "Peer streams cannot interrupt with mode=now"}).encode("utf-8")
                        self.send_response(422)
                        self.send_header("Content-Type", "application/json")
                        self.end_headers()
                        self.wfile.write(body)
                        return
                    server_ref.received.append(payload)
                    body = json.dumps({"ok": True, "id": f"dir-{len(server_ref.received)}"}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.end_headers()
                    self.wfile.write(body)
                else:
                    self.send_response(404)
                    self.end_headers()

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._httpd.server_port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()


@pytest.fixture()
def closed_env(tmp_path: Path):
    """Build an isolated DESK_HOME, a fake `desk` wrapper for `ls --json --all`, and a mock cockpit HTTP server."""
    desk_home = tmp_path / "desk-home"
    desk_home.mkdir()
    proj_dir = tmp_path / "repo"
    proj_dir.mkdir()

    # Seed isolated registry so `desk reply` lookup() works hermetically.
    registry = {
        "proj/alpha": {
            "id": "proj/alpha",
            "project": "proj",
            "name": "alpha",
            "dir": str(proj_dir),
            "agent": "claude",
            "runner": "tmux",
        },
        "proj/beta": {
            "id": "proj/beta",
            "project": "proj",
            "name": "beta",
            "dir": str(proj_dir),
            "agent": "agy",
            "runner": "tmux",
        },
        "proj/gamma": {
            "id": "proj/gamma",
            "project": "proj",
            "name": "gamma",
            "dir": str(proj_dir),
            "agent": "claude",
            "runner": "tmux",
        },
    }
    (desk_home / "streams.json").write_text(json.dumps(registry), encoding="utf-8")

    # Fake bin dir putting a shim `desk` on PATH: handles `ls --json --all` hermetically and
    # forwards `reply` (and everything else) straight to the real `bin/desk`.
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    shim = fake_bin / "desk"
    tab_uuid = "abcd1234-5678-90ab-cdef-111111111111"
    ls_rows = json.dumps(
        [
            {"id": "proj/alpha", "name": "alpha", "state": "working", "dir": str(proj_dir), "in_desk": True},
            {"id": "proj/beta", "name": "beta", "state": "working", "dir": str(proj_dir), "in_desk": True},
            {"id": "proj/gamma", "name": "gamma", "state": "working", "dir": str(proj_dir), "in_desk": True},
            {"id": "proj/parked", "name": "parked", "state": "parked", "dir": str(proj_dir), "in_desk": True},
            {"id": tab_uuid, "name": "outside-tab", "state": "idle", "dir": str(proj_dir), "in_desk": False},
        ]
    )
    shim.write_text(
        f"""#!/usr/bin/env bash
if [[ "$1" == "ls" ]]; then
  cat <<'JSON'
{ls_rows}
JSON
  exit 0
fi
exec {sys.executable!r} {str(DESK_BIN)!r} "$@"
""",
        encoding="utf-8",
    )
    shim.chmod(shim.stat().st_mode | stat.S_IXUSR)

    server = _MockCockpitServer()
    base_env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("DESK_STREAM", "TMUX", "TMUX_PANE", "DESK_HOME", "DESK_URL")
    }
    base_env["PATH"] = f"{fake_bin}:{base_env.get('PATH', '')}"
    base_env["DESK_HOME"] = str(desk_home)
    base_env["DESK_URL"] = server.url

    try:
        yield base_env, server, desk_home
    finally:
        server.close()


def _run_handoff(args: list[str], env: dict[str, str], stdin: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(HANDOFF_BIN), *args],
        input=stdin,
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )


def _run_desk(args: list[str], env: dict[str, str], stdin: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(DESK_BIN), *args],
        input=stdin,
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )


def test_closed_reply_ask_roundtrip_and_hop_guard(closed_env):
    env_base, server, desk_home = closed_env
    env_alpha = env_base | {"DESK_STREAM": "proj/alpha"}
    env_beta = env_base | {"DESK_STREAM": "proj/beta"}

    # 1) Peer --ask with --now is blocked before touching Phoenix.
    blocked_now = _run_handoff(["send", "proj/beta", "--ask", "--now"], env_alpha, "What port?")
    assert blocked_now.returncode != 0
    assert "next pause" in blocked_now.stderr
    assert server.received == []

    # 2) proj/alpha sends read-only --ask to proj/beta -> hop 1/2, peer-state recorded.
    ask = _run_handoff(["send", "proj/beta", "--ask"], env_alpha, "Exact schema of POST /invoices?")
    assert ask.returncode == 0, ask.stderr
    assert "read-only ask, reply requested" in ask.stdout
    assert len(server.received) == 1
    sent1 = server.received[0]
    assert sent1["streams"] == ["proj/beta"]
    assert sent1["mode"] == "next_pause"
    assert sent1["peer"] is True
    assert "(From proj/alpha · hop 1/2 · READ-ONLY QUESTION — do not edit files;" in sent1["text"]
    assert "Exact schema of POST /invoices?" in sent1["text"]

    beta_state = json.loads((desk_home / "peer-state" / "proj%2Fbeta.json").read_text())
    assert beta_state["reply_to"] == "proj/alpha"
    assert beta_state["hop"] == 1
    assert beta_state["mode"] == "ask"

    # 3) proj/beta replies via `desk reply` -> routed back to proj/alpha at hop 2/2 with notice=True.
    rep = _run_desk(["reply", "POST /invoices returns {id, total_cents}"], env_beta)
    assert rep.returncode == 0, rep.stderr
    assert "replied to proj/alpha (hop 2/2" in rep.stdout
    assert len(server.received) == 2
    sent2 = server.received[1]
    assert sent2["streams"] == ["proj/alpha"]
    assert sent2["mode"] == "next_pause"
    assert sent2["peer"] is True
    assert sent2["notice"] is True
    assert "(Reply from proj/beta · hop 2/2 — do not auto-reply)" in sent2["text"]

    # 4) Double-reply from proj/beta is blocked cleanly.
    dup = _run_desk(["reply", "second reply"], env_beta)
    assert dup.returncode != 0
    assert "no pending peer request" in dup.stderr
    assert len(server.received) == 2

    # 5) proj/alpha CANNOT auto-reply to a hop 2/2 reply (hard hop limit).
    hop_block = _run_desk(["reply", "thanks, one more thing"], env_alpha)
    assert hop_block.returncode != 0
    assert "hop limit reached (2/2)" in hop_block.stderr
    assert len(server.received) == 2

    # 6) proj/alpha CANNOT immediately ping-pong another `handoff send` without --force-human.
    pingpong = _run_handoff(["send", "proj/beta", "--reply"], env_alpha, "Actually check one more field")
    assert pingpong.returncode != 0
    assert "hop limit reached (2/2)" in pingpong.stderr
    assert len(server.received) == 2

    # 7) Explicit human override (`--force-human`) allows starting a new chain when requested.
    override = _run_handoff(
        ["send", "proj/beta", "--reply", "--force-human"],
        env_alpha,
        "User asked: follow up on tax field",
    )
    assert override.returncode == 0, override.stderr
    assert len(server.received) == 3


def test_default_peer_state_path_matches_when_desk_home_unset(tmp_path: Path):
    """Verify handoff and desk reply share ~/.local/state/desk/peer-state when DESK_HOME is unset."""
    fake_home = tmp_path / "home"
    state_dir = fake_home / ".local" / "state" / "desk"
    state_dir.mkdir(parents=True)
    proj_dir = tmp_path / "repo"
    proj_dir.mkdir()
    (state_dir / "streams.json").write_text(
        json.dumps(
            {
                "proj/alpha": {"id": "proj/alpha", "dir": str(proj_dir), "agent": "claude", "runner": "tmux"},
                "proj/beta": {"id": "proj/beta", "dir": str(proj_dir), "agent": "agy", "runner": "tmux"},
            }
        ),
        encoding="utf-8",
    )
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    shim = fake_bin / "desk"
    ls_rows = json.dumps(
        [
            {"id": "proj/alpha", "name": "alpha", "state": "working", "dir": str(proj_dir), "in_desk": True},
            {"id": "proj/beta", "name": "beta", "state": "working", "dir": str(proj_dir), "in_desk": True},
        ]
    )
    shim.write_text(
        f"#!/usr/bin/env bash\nif [[ \"$1\" == \"ls\" ]]; then cat <<'JSON'\n{ls_rows}\nJSON\nexit 0\nfi\nexec {sys.executable!r} {str(DESK_BIN)!r} \"$@\"\n",
        encoding="utf-8",
    )
    shim.chmod(shim.stat().st_mode | stat.S_IXUSR)

    server = _MockCockpitServer()
    try:
        base_env = {
            k: v
            for k, v in os.environ.items()
            if k not in ("DESK_STREAM", "TMUX", "TMUX_PANE", "DESK_HOME", "DESK_URL")
        }
        base_env["HOME"] = str(fake_home)
        base_env["PATH"] = f"{fake_bin}:{base_env.get('PATH', '')}"
        base_env["DESK_URL"] = server.url

        ask = _run_handoff(["send", "proj/beta", "--ask"], base_env | {"DESK_STREAM": "proj/alpha"}, "Port?")
        assert ask.returncode == 0, ask.stderr
        assert (state_dir / "peer-state" / "proj%2Fbeta.json").is_file()

        rep = _run_desk(["reply", "4475"], base_env | {"DESK_STREAM": "proj/beta"})
        assert rep.returncode == 0, rep.stderr
        assert len(server.received) == 2
    finally:
        server.close()


def test_handoff_reply_alias_and_dry_run(closed_env):
    env_base, server, _desk_home = closed_env
    env_alpha = env_base | {"DESK_STREAM": "proj/alpha"}
    env_beta = env_base | {"DESK_STREAM": "proj/beta"}

    # Dry-run send does not hit directive POST or write peer-state.
    dry = _run_handoff(["send", "proj/beta", "--reply", "--dry-run"], env_alpha, "Fix test")
    assert dry.returncode == 0, dry.stderr
    assert "would be submitted" in dry.stdout
    assert server.received == []

    # Real --reply send then `handoff reply --dry-run` + real `handoff reply`.
    send = _run_handoff(["send", "proj/beta", "--reply"], env_alpha, "Fix build")
    assert send.returncode == 0, send.stderr

    dry_rep = _run_handoff(["reply", "--dry-run", "Fixed build"], env_beta)
    assert dry_rep.returncode == 0, dry_rep.stderr
    assert "would reply to proj/alpha (hop 2/2" in dry_rep.stdout
    assert len(server.received) == 1

    real_rep = _run_handoff(["reply", "Fixed build in abc123"], env_beta)
    assert real_rep.returncode == 0, real_rep.stderr
    assert len(server.received) == 2
    assert "Fixed build in abc123" in server.received[1]["text"]


def test_hop_chaining_blocked_for_same_peer_third_peer_and_post_reply(closed_env):
    env_base, server, desk_home = closed_env
    env_alpha = env_base | {"DESK_STREAM": "proj/alpha"}
    env_beta = env_base | {"DESK_STREAM": "proj/beta"}

    # alpha -> beta --ask succeeds (hop 1/2).
    ask = _run_handoff(["send", "proj/beta", "--ask"], env_alpha, "Check invoice fields")
    assert ask.returncode == 0, ask.stderr
    assert len(server.received) == 1

    # beta CANNOT chain `handoff send proj/alpha --ask` (loop bypass) or plain `handoff send proj/alpha`.
    loop_ask = _run_handoff(["send", "proj/alpha", "--ask"], env_beta, "Loop back?")
    assert loop_ask.returncode != 0
    assert "desk reply" in loop_ask.stderr
    loop_plain = _run_handoff(["send", "proj/alpha"], env_beta, "Plain back")
    assert loop_plain.returncode != 0
    assert "desk reply" in loop_plain.stderr

    # beta CANNOT chain `handoff send proj/gamma --ask` (would create >2 hops).
    chain_third = _run_handoff(["send", "proj/gamma", "--ask"], env_beta, "Ask gamma too")
    assert chain_third.returncode != 0
    assert "already handling a peer request" in chain_third.stderr
    assert len(server.received) == 1

    # beta replies via `desk reply`, then CANNOT immediately chain to alpha OR gamma.
    rep = _run_desk(["reply", "Checked: {id, total_cents}"], env_beta)
    assert rep.returncode == 0, rep.stderr
    assert len(server.received) == 2

    post_reply_same = _run_handoff(["send", "proj/alpha", "--ask"], env_beta, "One more question")
    assert post_reply_same.returncode != 0
    assert "just replied" in post_reply_same.stderr
    post_reply_third = _run_handoff(["send", "proj/gamma", "--ask"], env_beta, "Chain to gamma")
    assert post_reply_third.returncode != 0
    assert "just replied" in post_reply_third.stderr
    assert len(server.received) == 2

    # Pending unanswered reply_to blocks chaining past 120s (within PEER_PENDING_TTL=1800s),
    # and expires cleanly once older than PEER_PENDING_TTL in BOTH `handoff` and `desk reply`.
    mid_ts = int(time.time()) - 300
    (desk_home / "peer-state" / "proj%2Fgamma.json").write_text(
        json.dumps({"from": "proj/alpha", "reply_to": "proj/alpha", "hop": 1, "ts": mid_ts}),
        encoding="utf-8",
    )
    env_gamma = env_base | {"DESK_STREAM": "proj/gamma"}
    mid_chain = _run_handoff(["send", "proj/beta", "--ask"], env_gamma, "5m task chaining")
    assert mid_chain.returncode != 0
    assert "already handling a peer request" in mid_chain.stderr
    assert len(server.received) == 2

    expired_ts = int(time.time()) - 2000
    (desk_home / "peer-state" / "proj%2Fgamma.json").write_text(
        json.dumps({"from": "proj/alpha", "reply_to": "proj/alpha", "hop": 1, "ts": expired_ts}),
        encoding="utf-8",
    )
    expired_rep = _run_desk(["reply", "Too late"], env_gamma)
    assert expired_rep.returncode != 0
    assert "no pending peer request" in expired_rep.stderr
    expired_send = _run_handoff(["send", "proj/beta", "--dry-run"], env_gamma, "Fresh task after TTL")
    assert expired_send.returncode == 0, expired_send.stderr


def test_peer_now_blocked_on_dry_run_and_without_reply(closed_env):
    env_base, server, _desk_home = closed_env
    env_alpha = env_base | {"DESK_STREAM": "proj/alpha"}

    blocked = _run_handoff(["send", "proj/beta", "--now", "--dry-run"], env_alpha, "Urgent")
    assert blocked.returncode != 0
    assert "next pause" in blocked.stderr
    assert server.received == []

    allowed = _run_handoff(
        ["send", "proj/beta", "--now", "--force-human", "--dry-run"], env_alpha, "Human urgent"
    )
    assert allowed.returncode == 0, allowed.stderr
    assert "immediate delivery requested" in allowed.stdout


def test_handoff_reply_preserves_leading_dash_and_flag_tokens(closed_env):
    env_base, server, _desk_home = closed_env
    env_alpha = env_base | {"DESK_STREAM": "proj/alpha"}
    env_beta = env_base | {"DESK_STREAM": "proj/beta"}

    ask1 = _run_handoff(["send", "proj/beta", "--ask"], env_alpha, "Confirm flag")
    assert ask1.returncode == 0, ask1.stderr
    # Must NOT be parsed as `desk reply --dry-run`!
    rep1 = _run_handoff(["reply", "--", "--dry-run", "confirmed"], env_beta)
    assert rep1.returncode == 0, rep1.stderr
    assert "replied to proj/alpha" in rep1.stdout
    assert len(server.received) == 2
    assert "--dry-run confirmed" in server.received[1]["text"]

    ask2 = _run_handoff(
        ["send", "proj/beta", "--ask", "--force-human"], env_alpha, "Confirm bullet"
    )
    assert ask2.returncode == 0, ask2.stderr
    rep2 = _run_handoff(["reply", "--", "- schema has id"], env_beta)
    assert rep2.returncode == 0, rep2.stderr
    assert len(server.received) == 4
    assert "- schema has id" in server.received[3]["text"]


def test_desk_home_isolation_uses_standalone_and_truthful_message(tmp_path: Path):
    """When DESK_HOME is set without DESK_URL, handoff must stay isolated from live Phoenix RPC."""
    desk_home = tmp_path / "desk-home"
    desk_home.mkdir()
    sent_log = tmp_path / "standalone-send.log"
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    shim = fake_bin / "desk"
    ls_rows = json.dumps(
        [
            {"id": "proj/alpha", "name": "alpha", "state": "working", "dir": str(tmp_path), "in_desk": True},
            {"id": "proj/beta", "name": "beta", "state": "working", "dir": str(tmp_path), "in_desk": True},
        ]
    )
    shim.write_text(
        f"""#!/usr/bin/env bash
if [[ "$1" == "ls" ]]; then
  cat <<'JSON'
{ls_rows}
JSON
  exit 0
fi
if [[ "$1" == "send" ]]; then
  printf '%s\\n' "$*" >> {str(sent_log)!r}
  exit 0
fi
exit 1
""",
        encoding="utf-8",
    )
    shim.chmod(shim.stat().st_mode | stat.S_IXUSR)

    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("DESK_STREAM", "TMUX", "TMUX_PANE", "DESK_HOME", "DESK_URL")
    }
    env["PATH"] = f"{fake_bin}:{env.get('PATH', '')}"
    env["DESK_HOME"] = str(desk_home)
    env["DESK_STREAM"] = "proj/alpha"

    dry = _run_handoff(["send", "proj/beta", "--dry-run"], env, "Standalone test")
    assert dry.returncode == 0, dry.stderr
    assert "would be sent to proj/beta" in dry.stdout
    assert "standalone desk send" in dry.stdout
    assert not sent_log.exists()

    real = _run_handoff(["send", "proj/beta"], env, "Standalone test")
    assert real.returncode == 0, real.stderr
    assert "sent to proj/beta" in real.stdout
    assert "standalone desk send" in real.stdout
    assert "proj/beta" in sent_log.read_text(encoding="utf-8")

    # Outside a Desk stream (`sender=None`), leading `-` text passes `--` so argparse won't choke.
    env_outside = {k: v for k, v in env.items() if k != "DESK_STREAM"}
    dash_send = _run_handoff(["send", "proj/beta"], env_outside, "- fix failing test")
    assert dash_send.returncode == 0, dash_send.stderr
    log_text = sent_log.read_text(encoding="utf-8")
    assert "-- - fix failing test" in log_text


def test_outside_claude_tab_roundtrip_and_dry_run_snapshot_validation(closed_env):
    env_base, server, desk_home = closed_env
    tab_uuid = "abcd1234-5678-90ab-cdef-111111111111"
    server.streams.append({"id": tab_uuid, "state_label": "Idle"})

    env_alpha = env_base | {"DESK_STREAM": "proj/alpha"}
    env_beta = env_base | {"DESK_STREAM": "proj/beta"}

    # Direction 1: Desk stream asks outside Claude tab -> header includes `--stream <tab-uuid>`.
    ask_tab = _run_handoff(["send", "abcd1234", "--ask"], env_alpha, "What branch is checked out?")
    assert ask_tab.returncode == 0, ask_tab.stderr
    assert f"desk reply --stream {tab_uuid}" in server.received[0]["text"]

    # Outside tab replies using `--stream <tab-uuid>` even though it is not in streams.json.
    tab_rep = _run_desk(["reply", "--stream", tab_uuid, "Branch is main"], env_base)
    assert tab_rep.returncode == 0, tab_rep.stderr
    assert "replied to proj/alpha (hop 2/2" in tab_rep.stdout
    assert server.received[1]["streams"] == ["proj/alpha"]

    # Direction 2: Outside tab asks Desk stream -> `desk reply` validates via Phoenix snapshot.
    (desk_home / "peer-state").mkdir(exist_ok=True)
    (desk_home / "peer-state" / "proj%2Fbeta.json").write_text(
        json.dumps({"from": tab_uuid, "reply_to": tab_uuid, "hop": 1, "ts": 1_900_000_000}),
        encoding="utf-8",
    )
    dry_ok = _run_desk(["reply", "--dry-run", "Answer for tab"], env_beta)
    assert dry_ok.returncode == 0, dry_ok.stderr
    assert f"would reply to {tab_uuid}" in dry_ok.stdout

    # If the outside tab disappears from Phoenix's snapshot, `--dry-run` fails cleanly.
    server.streams = [s for s in server.streams if s["id"] != tab_uuid]
    dry_missing = _run_desk(["reply", "--dry-run", "Answer for tab"], env_beta)
    assert dry_missing.returncode != 0
    assert "not running in Desk's view" in dry_missing.stderr

    # Restore tab in snapshot and deliver for real.
    server.streams.append({"id": tab_uuid, "state_label": "Idle"})
    real_back = _run_desk(["reply", "Answer for tab"], env_beta)
    assert real_back.returncode == 0, real_back.stderr
    assert server.received[2]["streams"] == [tab_uuid]


def test_handoff_own_pid_macos_ps_fallback(monkeypatch):
    import importlib.machinery
    import importlib.util

    loader = importlib.machinery.SourceFileLoader("desk_handoff_mod", str(HANDOFF_BIN))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)

    real_is_dir = Path.is_dir

    def fake_is_dir(self: Path) -> bool:
        if str(self) == "/proc":
            return False
        return real_is_dir(self)

    table = {
        "300": "200 /bin/zsh\n",
        "200": "100 /usr/local/bin/claude\n",
        "100": "1 /sbin/launchd\n",
    }

    def fake_run(cmd, **_kwargs):
        pid = cmd[-1]
        return subprocess.CompletedProcess(cmd, 0, stdout=table.get(pid, ""), stderr="")

    monkeypatch.setattr(Path, "is_dir", fake_is_dir)
    monkeypatch.setattr(mod.os, "getppid", lambda: 300)
    monkeypatch.setattr(mod.subprocess, "run", fake_run)
    assert mod.own_pid() == 200


def test_two_senders_cancellation_and_delivery_clock(closed_env):
    env, server, home = closed_env
    for who in ("alpha", "gamma"):
        result = _run_handoff(["send","proj/beta","--ask"], env | {"DESK_STREAM": "proj/"+who}, "Any changes?")
        assert result.returncode == 0, result.stderr
    beta = env | {"DESK_STREAM":"proj/beta"}
    refusal = _run_desk(["reply", "answer"], beta)
    assert refusal.returncode and "--request" in refusal.stderr
    path = home / "peer-state" / "proj%2Fbeta.json"
    state = json.loads(path.read_text())
    for key,item in state["inbox"].items():
        item["ts"] = int(time.time()) - 4000
        (path.parent / (key+".receipt")).write_text("cancelled" if item["from"]=="proj/alpha" else "delivered")
    path.write_text(json.dumps(state))
    reply = _run_desk(["reply", "answer"], beta)
    assert reply.returncode == 0, reply.stderr
    assert server.received[-1]["streams"] == ["proj/gamma"]
