"""Safety checks for Desk. Never use the developer's config, socket, or agent binaries."""

import concurrent.futures
import datetime
import importlib.machinery
import importlib.util
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import uuid
from pathlib import Path
from unittest.mock import patch

import pytest

ROOT = Path(__file__).resolve().parents[1]
loader = importlib.machinery.SourceFileLoader("audit_desk", str(ROOT / "bin/desk"))
spec = importlib.util.spec_from_loader(loader.name, loader)
desk = importlib.util.module_from_spec(spec)
loader.exec_module(desk)


@pytest.fixture
def isolated(tmp_path, monkeypatch):
    sock = "test-desk-" + uuid.uuid4().hex[:12]
    home = tmp_path / "test home"
    home.mkdir()
    (home / ".hushlogin").touch()
    for var in (
        "DESK_URL",
        "DESK_STREAM",
        "TMUX",
        "TMUX_PANE",
        "DESK_SKILL_DIR",
        "DESK_AGY_HOOKS_FILE",
        "DESK_BOOT_TIMEOUT",
        "DESK_AGY_HOME",
        "DESK_OPENCODE_DB",
        "CODEX_HOME",
        "PI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "OPENROUTER_API_KEY",
        "GEMINI_API_KEY",
        "DESK_BRIDGE_TOKEN",
        "DESK_BRIDGE_ALLOW_UNPAIRED",
        "AGENT_DESK_BIN_DIR",
    ):
        monkeypatch.delenv(var, raising=False)
    monkeypatch.setenv("DESK_TMUX_SOCKET", sock)
    monkeypatch.setenv("DESK_HOME", str(tmp_path / "state"))
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("SHELL", "/bin/bash")
    # Build a minimal PATH before tmux starts so developer-installed agent CLIs
    # (e.g. ~/.local/bin/pi or Homebrew agent binaries) never leak into tests.
    sysbin = tmp_path / "_sysbin"
    sysbin.mkdir()
    (sysbin / "python3").symlink_to(sys.executable)
    for tool in ("tmux", "git"):
        resolved = shutil.which(tool)
        if resolved:
            (sysbin / tool).symlink_to(resolved)
    monkeypatch.setenv(
        "PATH",
        os.pathsep.join([str(tmp_path), str(sysbin), "/usr/bin", "/bin"]),
    )
    monkeypatch.setenv("DESK_NO_UPDATE_CHECK", "1")
    desk.write_json(desk.config_file(), {"app": str(tmp_path)})
    try:
        yield tmp_path
    finally:
        subprocess.run(
            ["tmux", "-L", sock, "kill-server"], capture_output=True, check=False
        )


def cli(*args, success=True):
    run = subprocess.run(
        [str(ROOT / "bin/desk"), *args],
        capture_output=True,
        text=True,
        timeout=18,
        check=False,
    )
    assert (run.returncode == 0) == success, (run.stdout, run.stderr)
    return run


def fake_agent(folder, name, content="exec sleep 45"):
    script = folder / name
    script.write_text("#!/bin/sh\n" + content + "\n")
    script.chmod(0o755)


@pytest.mark.parametrize("suffix", ["Z", "+00:00", ""])
def test_recent_vocabulary_cache_suppresses_network_even_after_edits(isolated, suffix):
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S")
    cached = {"terms": ["Desk"], "updated_at": now + suffix, "source_hash": "earlier"}
    desk.write_json(desk._voice_vocab_path("app"), cached)
    with (
        patch.object(desk, "_voice_cfg", return_value={"auto_vocab": True}),
        patch.object(desk, "_collect_project_vocab_snapshot", return_value="edited"),
        patch.object(desk, "_voice_api_key", side_effect=AssertionError("cache bypass")),
    ):
        assert desk._refresh_project_vocab("app", isolated, False) == cached


def test_corrupt_status_hint_does_not_block_other_streams(isolated):
    folder = desk.agy_status_dir()
    folder.mkdir(parents=True, exist_ok=True)
    broken = folder / "broken.json"
    broken.write_text("{")
    row = {"id": "app/one", "history": [desk.segment("agy")]}
    other = folder / "active.json"
    desk.write_json(other, {"stream": row["id"], "state": "needs you"})
    assert desk.agy_waiting_state(row, {}) == "needs you"
    desk.clear_agy_status(row)
    assert broken.read_text() == "{"
    assert not other.exists()
    assert desk.agy_waiting_state(row, {}) is None


def test_voice_and_config_recovery(isolated):
    desk.write_json(
        desk.user_config_file(), {"voice": {"provider": "gemini", "api_key": "test"}}
    )
    assert desk._voice_api_key("openrouter", desk._voice_cfg()) == ""
    assert desk.user_config_file().stat().st_mode & 0o077 == 0
    with patch.object(
        desk.urllib.request,
        "urlopen",
        side_effect=AssertionError("unexpected connection"),
    ):
        assert desk._refresh_project_vocab("app", isolated, False) is None
        assert desk._cockpit_url() is None
    desk.user_config_file().write_text("{bad")
    err = cli("doctor", success=False).stderr
    assert "config.json" in err and "Traceback" not in err
    cli("--help")
    assert desk.user_config_file().read_text() == "{bad"


def test_failed_launch_restore_and_replacement(isolated):
    fake_agent(isolated, "pi", "exit 8")
    cli("new", "app", "demo", "--agent", "pi", success=False)
    assert "app/demo" not in desk.read_json(desk.registry_file())
    fake_agent(isolated, "pi")
    cli("new", "app", "demo", "--agent", "pi")
    pane = desk.agent_pane("app/demo")
    (isolated / "pi").unlink()
    cli("reload", "app/demo", "--force", success=False)
    assert desk.agent_pane("app/demo") == pane
    cli("park", "app/demo")
    cli("restore", "app/demo", success=False)
    assert desk.read_json(desk.registry_file())["app/demo"]["parked"]


@pytest.mark.parametrize("state", ["busy", "needs you: approve", "open", "idle"])
def test_shell_output_requires_idle_launch(isolated, state):
    fake_agent(isolated, "pi")
    cli("new", "app", "share", "--agent", "pi")
    row = desk.read_json(desk.registry_file())["app/share"]
    token = desk.launch_key(row)
    with (
        patch.object(desk, "state_of", return_value=(state, "")),
        patch.object(desk, "screen_of", return_value="prompt"),
        patch.object(desk, "claude_agents", return_value={}),
        patch.object(desk, "type_into") as paste,
    ):
        result = desk.main(["send", "app/share", "--if-launch", token, "--if-idle", "--", "output"])
        assert (result == 0) == (state == "idle")
        assert paste.call_count == int(state == "idle")


def test_stale_sends_collisions_and_request_lifetime(isolated):
    fake_agent(isolated, "pi")
    cli("new", "app", "a.b", "--agent", "pi")
    cli("new", "app", "a_b", "--agent", "pi", success=False)
    cli("send", "app/a.b", "danger", "--if-launch", "stale", success=False)
    cli("shell", "app/a.b", "--on-done", success=False)
    cli("shell", "app/a.b", "--expect", "ready", success=False)
    cli("shell", "app/a.b", "--cmd", "one")
    cli("shell", "app/a.b", "--cmd", "two")
    assert len(list(desk.shell_requests_dir().glob("*.json"))) == 2
    cli("shell", "app/a.b", "--cmd", "x\x1b[A", success=False)
    (desk.home() / "active_stream").write_text("app/a.b")
    cli("paste", "no target", success=False)
    cli("rm", "app/a.b", "--park")
    assert not list(desk.shell_requests_dir().glob("*.json"))


def test_parked_switch_and_stale_discovery(isolated):
    entry = {
        "id": "app/tab",
        "history": [desk.segment("codex")],
        "parked": True,
        "dir": str(isolated),
    }
    stale = json.loads(json.dumps(entry))
    entry["history"].append(desk.segment("codex"))
    desk.write_json(desk.registry_file(), {"app/tab": entry})
    with patch.object(desk, "find_conversation", return_value="old"):
        assert desk.remember_conversation({}, stale) is None
    assert desk.conversation_of(desk.read_json(desk.registry_file())["app/tab"]) is None
    assert (
        "read-only"
        in cli("switch", "app/tab", "--to", "opencode", success=False).stderr
    )
    for template in [desk.READ_PROMPT, desk.FIRST_PROMPT]:
        path = "/new home/دوك/hello world.md"
        msg = template.format(stream="app/tab", source="agy", path=path)
        assert desk._parse_handoff_marker(msg) == ("app/tab", path)


def test_parallel_send_uses_private_buffers(isolated):
    calls = []
    with (
        patch.object(desk, "tmux", side_effect=lambda *args, **kw: calls.append(args)),
        concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool,
    ):
        list(pool.map(lambda i: desk.type_into("%1", str(i), False), range(32)))
    assert len({row[2] for row in calls[::3]}) == 32
    for put, paste, enter in zip(calls[::3], calls[1::3], calls[2::3]):
        assert put[2] == paste[4] and enter[-1] == "Enter"


def test_worktree_is_real_and_reused(isolated):
    def git(*args):
        subprocess.run(
            ["git", "-C", str(isolated), *args], check=True, capture_output=True
        )

    git("init", "-q")
    git(
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.org",
        "commit",
        "--allow-empty",
        "-m",
        "init",
    )
    cli("new", "app", "bad", "--agent", "codex", "--worktree", success=False)
    fake_agent(
        isolated,
        "claude",
        'if [ "$1" = agents ]; then echo "[]"; exit 0; fi; exec sleep 45',
    )
    cli("new", "app", "feature", "--agent", "claude", "--worktree")
    entry = desk.read_json(desk.registry_file())["app/feature"]
    folder = Path(entry["dir"])
    assert (folder / ".git").is_file() and folder != isolated
    cli("park", "app/feature")
    cli("restore", "app/feature")
    assert desk.read_json(desk.registry_file())["app/feature"]["dir"] == str(folder)


def test_skill_ownership_survives_user_edits(isolated):
    cli("init", "--no-agy-hooks")
    skill = Path.home() / ".agents/skills/desk"
    link = Path.home() / ".claude/skills/desk"
    link.unlink()
    link.symlink_to(isolated)
    (skill / "notes").write_text("local")
    (skill / "SKILL.md").write_text("edited")
    cli("init", "--no-agy-hooks", "--force")
    cli("uninstall", "--keep-bins")
    assert link.is_symlink()
    assert (skill / "notes").read_text() == "local"
    assert (skill / "SKILL.md").read_text() == "edited"
    assert not (skill / "scripts/handoff").exists()


def test_unpaired_bridge_is_disabled(isolated):
    result = subprocess.run(
        ["python3", str(ROOT / "scripts/termux-bridge.py")],
        capture_output=True,
        timeout=3,
        check=False,
    )
    assert result.returncode == 1 and b"DESK_BRIDGE_TOKEN" in result.stderr


def test_two_unbound_streams_require_an_explicit_choice(isolated):
    def row(name):
        return {"id": name, "dir": str(isolated), "history": [desk.segment("codex")]}

    streams = {"app/a": row("app/a"), "app/b": row("app/b")}
    desk.write_json(desk.registry_file(), streams)
    assert desk.find_conversation(streams["app/a"], streams) is None
    with (
        patch.object(
            desk, "saved_codex_conversations", return_value=["right", "outside"]
        ),
        patch.object(desk, "codex_conversation_folder", return_value=str(isolated)),
    ):
        assert desk.main(["bind", "app/a", "right"]) == 0
        assert desk.main(["bind", "app/b", "right"]) == 1
    assert (
        desk.conversation_of(desk.read_json(desk.registry_file())["app/a"]) == "right"
    )
    assert desk.conversation_of(desk.read_json(desk.registry_file())["app/b"]) is None


def test_installer_refuses_unrelated_files_before_build(isolated, monkeypatch):
    dest = isolated / "commands"
    dest.mkdir()
    (dest / "desk-ask").write_text("user script")
    monkeypatch.setenv("AGENT_DESK_BIN_DIR", str(dest))
    result = subprocess.run(
        ["bash", str(ROOT / "scripts/install.sh")],
        capture_output=True,
        timeout=5,
        check=False,
    )
    assert result.returncode == 1 and b"Refusing to replace" in result.stderr
    assert (dest / "desk-ask").read_text() == "user script"
    assert not (dest / "desk").exists()


def test_termux_pair_and_upload_with_local_stubs(isolated):
    fake_agent(isolated, "ssh", 'shift; exec /bin/bash -c "$1"')
    fake_agent(isolated, "desk", 'printf "%s\\n" "$@" > "$HOME/args"')
    subprocess.run(
        ["bash", str(ROOT / "scripts/termux-setup.sh"), "testhost"],
        check=True,
        capture_output=True,
    )
    key = Path.home() / ".config/desk/bridge-token"
    assert key.stat().st_mode & 0o077 == 0 and len(key.read_text().strip()) == 64
    assert (desk.home() / "bridge-token").read_bytes() == key.read_bytes()
    path = isolated / "my image.png"
    path.write_bytes(b"test")
    hook = Path.home() / "bin/termux-file-editor"
    env = dict(os.environ, DESK_SHARE_STREAM="")
    assert (
        subprocess.run(
            [str(hook), str(path)], env=env, cwd=Path.home(), check=False
        ).returncode
        != 0
    )
    env["DESK_SHARE_STREAM"] = "app/target"
    subprocess.run([str(hook), str(path)], env=env, cwd=Path.home(), check=True)
    cmd = (Path.home() / "args").read_text().splitlines()
    assert cmd[:2] == ["paste", "--stream=app/target"]
    assert Path(cmd[2].rstrip()).read_bytes() == b"test"


def test_successful_reload_changes_only_the_target_pane(isolated):
    fake_agent(isolated, "pi")
    cli("new", "app", "target", "--agent", "pi")
    cli("new", "app", "neighbor", "--agent", "pi")
    old = desk.agent_pane("app/target")
    other = desk.agent_pane("app/neighbor")
    cli("reload", "app/target", "--force")
    assert desk.agent_pane("app/target") != old
    assert desk.agent_pane("app/neighbor") == other


def test_retention_cleanup_includes_new_and_old_sample_ids(isolated, monkeypatch):
    monkeypatch.setenv("DESK_STATE_DIR", str(isolated))
    samples = desk._voice_samples_dir()
    samples.mkdir(parents=True)
    for name in ["sample-1.wav", "sample-2-3.json", "sample-2-3.m4a", "personal.wav"]:
        (samples / name).touch()
    cli("voice", "clear")
    assert [p.name for p in samples.iterdir()] == ["personal.wav"]


def test_fresh_install_keeps_other_servers_bindings(isolated, monkeypatch):
    other = os.environ["DESK_TMUX_SOCKET"]

    def original(*args):
        return subprocess.run(
            ["tmux", "-L", other, *args], check=True, capture_output=True, text=True
        ).stdout

    original("new-session", "-d", "-s", "other", "sleep 30")
    prefix = original("show-options", "-gv", "prefix")
    monkeypatch.delenv("DESK_TMUX_SOCKET")
    monkeypatch.delenv("DESK_SHARED_TMUX_CONFIG", raising=False)
    cli("init", "--no-skill", "--no-agy-hooks")
    socket = (desk.home() / "tmux-socket").read_text()
    assert socket.startswith("desk-") and socket != other
    try:
        fake_agent(isolated, "pi")
        cli("new", "app", "target", "--agent", "pi")
        cli("reload", "app/target", "--force")
        cli("uninstall", "--keep-bins")
        assert original("show-options", "-gv", "prefix") == prefix
        assert original("list-sessions", "-F", "#{session_name}").splitlines() == [
            "other"
        ]
    finally:
        subprocess.run(
            ["tmux", "-L", socket, "kill-server"], capture_output=True, check=False
        )


def test_edited_older_opencode_chat_does_not_identify_launch(isolated):
    entry = {"id": "app/a", "dir": str(isolated), "history": [desk.segment("opencode")]}
    started = desk.current(entry)["started"]
    chat = {"id": "outside", "created": started - 200, "updated": started + 5}
    with patch.object(desk, "_opencode_sessions_in_dir", return_value=[chat]):
        assert desk.find_conversation(entry, {"app/a": entry}) is None
    name = "now-codex-to-agy-" + "a" * 32 + ".md"
    assert desk.same_handoff("/old home/" + name, "/new home/" + name)


@pytest.mark.parametrize("operation", ["reload", "restore"])
def test_fresh_relaunch_rejects_previous_launch(isolated, operation):
    fake_agent(isolated, "codex")
    cli("new", "app", "restart", "--agent", "codex")
    old = desk.read_json(desk.registry_file())["app/restart"]
    if operation == "restore":
        cli("park", "app/restart")
        cli("restore", "app/restart")
    else:
        cli("reload", "app/restart", "--force")
    current = desk.read_json(desk.registry_file())["app/restart"]
    assert desk.launch_key(old) != desk.launch_key(current)
    cli(
        "send", "app/restart", "old", "--if-launch", desk.launch_key(old), success=False
    )
    with patch.object(desk, "find_conversation", return_value="stale"):
        assert desk.remember_conversation({}, old) is None


def test_empty_parked_switch_does_not_start_agent(isolated):
    fake_agent(isolated, "pi")
    fake_agent(isolated, "codex")
    cli("new", "app", "blank", "--agent", "pi")
    cli("park", "app/blank")
    cli("switch", "app/blank", "--to", "codex")
    entry = desk.read_json(desk.registry_file())["app/blank"]
    assert entry["parked"]
    assert "app/blank" not in desk.open_sessions()
    assert desk.harness_of(entry) == "codex"


def test_reload_registry_failure_restores_previous_pane(isolated):
    fake_agent(isolated, "pi")
    cli("new", "app", "original", "--agent", "pi")
    pane = desk.agent_pane("app/original")
    before = desk.registry_file().read_bytes()
    with patch.object(desk, "write_json", side_effect=OSError("disk full")):
        assert desk.main(["reload", "app/original", "--force"]) == 1
    assert desk.registry_file().read_bytes() == before
    assert desk.agent_pane("app/original") == pane
    assert list(desk.open_sessions()) == ["app/original"]


def test_purge_preserves_unrelated_state_and_user_hook(isolated):
    hooks = desk.agy_hooks_file()
    user = {desk.AGY_HOOK_NAME: {"user": "owned"}}
    desk.write_json(hooks, user)
    cli("init", "--agy-hooks", "--no-skill")
    assert desk.read_json(hooks) == user
    note = desk.home() / "notes"
    note.write_text("personal")
    extra = desk.agy_status_dir() / "custom.json"
    desk.write_json(extra, {"personal": True})
    cli("uninstall", "--keep-bins", "--purge")
    assert desk.read_json(hooks) == user
    assert note.read_text() == "personal" and desk.read_json(extra)["personal"]


def test_hook_edits_survive_reinstall_and_uninstall(isolated):
    cli("init", "--agy-hooks", "--no-skill")
    hooks = desk.agy_hooks_file()
    assert desk.AGY_HOOK_NAME in desk.read_json(hooks)
    edited = {desk.AGY_HOOK_NAME: {"custom": True}}
    desk.write_json(hooks, edited)
    cli("init", "--agy-hooks", "--no-skill")
    cli("uninstall", "--keep-bins")
    assert desk.read_json(hooks) == edited


def test_incomplete_legacy_update_leaves_install_untouched(isolated):
    target = isolated / "installed"
    target.mkdir()
    (target / "VERSION").write_text("1.0.0")
    staged = isolated / "candidate"
    (staged / "bin").mkdir(parents=True)
    for name in ("desk", "desk-ui"):
        (staged / "bin" / name).touch()
    with pytest.raises(desk.Refused, match="Incomplete release"):
        desk._install_staged_tarball(staged, target, "1.1.0")
    assert (target / "VERSION").read_text() == "1.0.0"


def test_saved_worktree_from_legacy_registry_is_verified_on_restore(isolated):
    def git(*args):
        subprocess.run(
            ["git", "-C", str(isolated), *args], check=True, capture_output=True
        )

    git("init", "-q")
    git(
        "-c",
        "user.name=Test",
        "-c",
        "user.email=user@example.org",
        "commit",
        "--allow-empty",
        "-m",
        "start",
    )
    actual = isolated / ".claude/worktrees/legacy"
    git("worktree", "add", "-b", "work", str(actual))
    fake_agent(
        isolated,
        "claude",
        'if [ "$1" = agents ]; then echo "[]"; exit 0; fi; pwd > agent.cwd; exec sleep 45',
    )
    seg = desk.segment("claude", str(uuid.uuid4()))
    seg.pop("launch")
    row = {
        "id": "app/legacy",
        "project": "app",
        "stream": "legacy",
        "parked": True,
        "dir": str(isolated),
        "worktree": "legacy",
        "history": [seg],
    }
    desk.write_json(desk.registry_file(), {row["id"]: row})
    desk.write_json(desk.config_file(), {})
    err = cli("restore", "app/legacy", success=False).stderr
    assert "Traceback" not in err
    desk.write_json(desk.config_file(), {"app": str(isolated)})
    cli("restore", "app/legacy")
    assert desk.read_json(desk.registry_file())[row["id"]]["dir"] == str(actual)
    assert (actual / "agent.cwd").read_text().strip() == str(actual)
    assert not (isolated / "agent.cwd").exists()


def test_conflicting_session_isolated_and_old_alias_repairable(isolated):
    fake_agent(isolated, "pi")
    cli("new", "app", "a.b", "--agent", "pi")
    cli("new", "app", "other", "--agent", "pi")
    original = desk.agent_pane("app/a.b")
    rows = desk.read_json(desk.registry_file())
    rows["app/a_b"] = dict(rows["app/a.b"], id="app/a_b", stream="a_b", parked=True)
    desk.write_json(desk.registry_file(), rows)
    listed = {r["id"]: r for r in json.loads(cli("ls", "--json").stdout)}
    assert listed["app/a_b"]["ownership_conflict"]
    assert not listed["app/other"]["ownership_conflict"]
    cli("rename", "app/a_b", "fixed")
    assert desk.agent_pane("app/a.b") == original
    desk.tmux("set-option", "-t", original, "@desk_owner", "another")
    listed = {r["id"]: r for r in json.loads(cli("ls", "--json").stdout)}
    assert listed["app/a.b"]["ownership_conflict"]
    assert not listed["app/other"]["ownership_conflict"]
    cli("park", "app/a.b", success=False)
    desk.peer_state_dir().mkdir(exist_ok=True)
    bad = desk.peer_state_dir() / "unrelated.json"
    bad.write_text("{broken")
    cli("rm", "app/fixed")
    assert bad.read_text() == "{broken"


def test_reload_gate_and_slow_shell(isolated, monkeypatch):
    shell = isolated / "slow-shell"
    shell.write_text('#!/bin/sh\nsleep 5.1\nexec /bin/bash "$@"\n')
    shell.chmod(0o755)
    monkeypatch.setenv("SHELL", str(shell))
    fake_agent(isolated, "pi")
    cli("new", "app", "slow", "--agent", "pi")
    old = desk.agent_pane("app/slow")
    monkeypatch.setenv("SHELL", "/bin/bash")
    fake_agent(
        isolated, "pi", 'tmux list-panes -a -F "#{pane_id}" > seen; exec sleep 45'
    )
    cli("reload", "app/slow", "--force")
    assert old not in (isolated / "seen").read_text().splitlines()
    fake_agent(isolated, "pi", "exit 9")
    assert "restore" in cli("reload", "app/slow", "--force", success=False).stderr
    fake_agent(isolated, "pi")
    cli("restore", "app/slow")


def test_legacy_skill_reclaims_only_known_content(isolated):
    skill = Path.home() / ".agents/skills/desk"
    (skill / "scripts").mkdir(parents=True)
    (skill / "scripts/handoff").write_bytes(
        (ROOT / "skills/desk/scripts/handoff").read_bytes()
    )
    (skill / "SKILL.md").write_text("edited by owner")
    desk.write_json(
        desk.install_manifest_file(),
        {"skill": {"dir": str(skill), "installed_by_desk": True}},
    )
    cli("init", "--force", "--no-agy-hooks")
    managed = desk.read_json(desk.install_manifest_file())["skill"]["files"]
    assert "scripts/handoff" in managed and "SKILL.md" not in managed
    assert (skill / "SKILL.md").read_text() == "edited by owner"


def test_previously_parked_unbound_peer_has_no_overlapping_launch(isolated):
    active = {
        "id": "app/active",
        "history": [desk.segment("codex")],
        "dir": str(isolated),
    }
    inactive = dict(
        active,
        id="app/old",
        parked=True,
        parked_at=desk.current(active)["started"] - 50,
    )
    assert desk.find_conversation(active, {"app/old": inactive}) is None
    assert "_ambiguous" not in active


@pytest.mark.parametrize("reinstall", [False, True])
def test_legacy_hook_recognized_on_upgrade_or_removal(isolated, reinstall):
    cli("init", "--agy-hooks", "--no-skill")
    manifest = desk.read_json(desk.install_manifest_file())
    del manifest["agy_hooks"]["spec"]
    desk.write_json(desk.install_manifest_file(), manifest)
    if reinstall:
        cli("init", "--agy-hooks", "--no-skill")
        saved = desk.read_json(desk.install_manifest_file())["agy_hooks"]["spec"]
        assert saved == desk.agy_hook_spec(desk.agy_hook_command_path())
    cli("uninstall", "--keep-bins")
    assert not desk.agy_hooks_file().exists()


def test_legacy_skill_digest_matches_previous_bundle(isolated):
    dest = isolated / "previous"
    source = isolated / "replacement"
    if not (ROOT / ".git").exists():
        pytest.skip("Previous release tree unavailable in an exported source archive")
    for rel in ("scripts/handoff", "SKILL.md", "MULTI-STREAM.md"):
        old = subprocess.run(
            ["git", "-C", str(ROOT), "show", f"c57789e:skills/desk/{rel}"],
            capture_output=True,
            check=False,
        )
        if old.returncode:
            pytest.skip("Previous release tree unavailable in a shallow checkout")
        (dest / rel).parent.mkdir(parents=True, exist_ok=True)
        (dest / rel).write_bytes(old.stdout)
        (source / rel).parent.mkdir(parents=True, exist_ok=True)
        (source / rel).write_text("replacement")
    skill = {"installed_by_desk": True, "dir": str(dest)}
    assert desk.managed_skill_files(skill, dest, source) == desk.skill_hashes(dest)
    (dest / "SKILL.md").write_text("personal edits")
    assert "SKILL.md" not in desk.managed_skill_files(skill, dest, source)


def test_same_conversation_continuity_with_new_process_guard(isolated):
    fake_agent(isolated, "pi")
    cli("new", "app", "test", "--agent", "pi")
    original = desk.read_json(desk.registry_file())["app/test"]
    first = desk.launch_key(original)
    for _ in range(2):
        cli("reload", "app/test", "--force")
        row = json.loads(cli("ls", "--json").stdout)[0]
        assert row["delivery_launch"] == first
        assert row["launch"] != first
    cli("send", "app/test", "stale command", "--if-launch", first, success=False)
    fresh = desk.read_json(desk.registry_file())["app/test"]
    desk.rotate_launch(fresh, resume=False)
    assert "delivery_launch" not in desk.current(fresh)


def test_reload_rolls_back_when_old_session_cannot_close(isolated):
    fake_agent(isolated, "pi")
    cli("new", "app", "test", "--agent", "pi")
    original = desk.agent_pane("app/test")
    before = desk.read_json(desk.registry_file())
    with patch.object(desk, "kill_session_tree", return_value=None):
        assert desk.main(["reload", "app/test", "--force"]) == 1
    assert desk.agent_pane("app/test") == original
    assert list(desk.open_sessions()) == ["app/test"]
    assert desk.read_json(desk.registry_file()) == before


@pytest.mark.parametrize(
    "resume_args, follows",
    [([], False), (["--latest"], False), (["--id={conversation}"], True)],
)
def test_custom_resume_requires_explicit_chat_id_for_pending_work(
    isolated, resume_args, follows
):
    fake_agent(isolated, "localapp", 'printf "%s\\n" "$@" > args; exec sleep 45')
    desk.write_json(
        desk.user_config_file(),
        {"harnesses": {"localapp": {"binary": "localapp", "pi_like": True}}},
    )
    cli("new", "app", "test", "--agent", "localapp")
    entry = desk.read_json(desk.registry_file())["app/test"]
    old = desk.launch_key(entry)
    cid = desk.conversation_of(entry)
    assert cid
    desk.write_json(
        desk.user_config_file(),
        {"harnesses": {"localapp": {"binary": "localapp", "resume_args": resume_args}}},
    )
    cli("reload", "app/test", "--force")
    row = json.loads(cli("ls", "--json").stdout)[0]
    assert (cid in (isolated / "args").read_text()) == follows
    assert row["delivery_launch"] == (old if follows else None)
    assert row["launch"] != old


@pytest.mark.parametrize("changed", ["branch", "head"])
def test_git_update_rechecks_branch_and_head_after_build(isolated, changed):
    repo = isolated / "install"
    (repo / ".git").mkdir(parents=True)
    (repo / "bin").mkdir()
    (repo / "bin/desk-ui").write_text("original")
    built = False

    def run(args, **kwargs):
        nonlocal built
        result = ""
        if args[0].endswith("/scripts/build-ui.sh"):
            ui = Path(kwargs["cwd"]) / "bin/desk-ui"
            ui.parent.mkdir(parents=True)
            ui.write_text("candidate")
            built = True
        elif "symbolic-ref" in args:
            result = "other" if built and changed == "branch" else "main"
        elif "rev-parse" in args:
            result = "b" if built and changed == "head" else "a"
        assert "merge" not in args
        return subprocess.CompletedProcess(args, 0, result, "")

    with (
        patch.object(desk, "REPO", repo),
        patch.object(subprocess, "run", side_effect=run),
    ):
        assert desk.main(["update"]) == 1
    assert built and (repo / "bin/desk-ui").read_text() == "original"


def test_only_an_already_bound_and_available_chat_inherits_work(isolated):
    row = {
        "id": "app/chat",
        "dir": str(isolated),
        "history": [desk.segment("codex", "saved")],
    }
    assert not desk.can_carry_delivery(row, None)
    assert not desk.can_carry_delivery(row, "different")
    assert not desk.can_carry_delivery(row, "saved")
    with patch.object(desk, "codex_conversation_folder", return_value=str(isolated)):
        assert desk.can_carry_delivery(row, "saved")
    with patch.object(
        desk, "codex_conversation_folder", return_value=str(isolated.parent)
    ):
        assert not desk.can_carry_delivery(row, "saved")
    row["history"] = [desk.segment("agy", "missing")]
    assert not desk.can_carry_delivery(row, "missing")
    row["history"] = [desk.segment("pi", "chat")]
    assert desk._should_resume_entry({}, row, desk.configured_harnesses(), "chat")
    row["runner"] = "aoe"
    assert not desk.can_carry_delivery(row, "chat")


def test_supported_chat_delivery_paths(isolated):
    for agent in ["pi", "claude"]:
        entry = {
            "id": "app/chat",
            "dir": str(isolated),
            "history": [desk.segment(agent, "bound")],
        }
        assert desk.can_carry_delivery(entry, "bound")
    db = desk.opencode_db()
    db.parent.mkdir(parents=True, exist_ok=True)
    with sqlite3.connect(db) as conn:
        conn.execute(
            "CREATE TABLE session(id, directory, title, time_created, time_updated, parent_id)"
        )
        conn.execute(
            "INSERT INTO session VALUES ('valid', ?, 'title', 0, 0, NULL)",
            (str(isolated),),
        )
        conn.execute(
            "INSERT INTO session VALUES ('child', ?, 'child', 0, 0, 'valid')",
            (str(isolated),),
        )
    for chat, follows in [("valid", True), ("child", False), ("missing", False)]:
        entry = {"dir": str(isolated), "history": [desk.segment("opencode", chat)]}
        assert desk.can_carry_delivery(entry, chat) is follows


def test_bound_codex_chat_survives_both_restart_paths(isolated):
    fake_agent(isolated, "codex")
    cli("new", "app", "pinned", "--agent", "codex")
    seg = desk.current(desk.read_json(desk.registry_file())["app/pinned"])
    folder = desk.codex_sessions() / "2026/12/13"
    folder.mkdir(parents=True)
    meta = {"type": "session_meta", "payload": {"id": "test-id", "cwd": str(isolated)}}
    (folder / "rollout-sample-test-id.jsonl").write_text(json.dumps(meta) + "\n")
    cli("bind", "app/pinned", "test-id")
    cli("reload", "app/pinned", "--force")
    assert json.loads(cli("ls", "--json").stdout)[0]["delivery_launch"] == seg["launch"]
    cli("park", "app/pinned")
    cli("restore", "app/pinned")
    assert json.loads(cli("ls", "--json").stdout)[0]["delivery_launch"] == seg["launch"]
    with patch.object(
        desk, "codex_meta", side_effect=AssertionError("unrelated record read")
    ):
        assert desk.codex_conversation_folder("notthere", scan_all=False) is None
        missing = {"dir": str(isolated), "history": [desk.segment("codex", "notthere")]}
        assert not desk.can_carry_delivery(missing, "notthere")


def test_stream_listing_reports_wrapper_capability(isolated):
    fake_agent(isolated, "localapp")
    fake_agent(isolated, "pi")
    desk.write_json(
        desk.user_config_file(),
        {"harnesses": {"localapp": {"binary": "localapp", "claude_like": True}}},
    )
    cli("new", "app", "wrapped", "--agent", "localapp")
    cli("new", "app", "plain", "--agent", "pi")
    rows = {r["id"]: r for r in json.loads(cli("ls", "--json").stdout)}
    assert rows["app/wrapped"]["claude_like"] is True
    assert rows["app/plain"]["claude_like"] is False
