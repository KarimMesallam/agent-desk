#!/usr/bin/env python3
"""Lightweight Termux companion bridge for Agent Desk over SSH RemoteForward.

Listens strictly on 127.0.0.1:19876 on Android (Termux) and is exposed to the
remote Desk host only through SSH `RemoteForward 19876 127.0.0.1:19876`.

Endpoints:
  GET  /health            -> 200 {"ok": true}
  POST /open              -> {"url": "https://..."} -> launches `termux-open-url`
  GET  /latest-screenshot -> raw bytes of newest Android screenshot + X-Filename
"""

from __future__ import annotations

import hmac
import http.server
import io
import json
import math
import mimetypes
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import wave
from pathlib import Path

HOST = "127.0.0.1"
PORT = int(os.environ.get("DESK_BRIDGE_PORT", "19876"))
TOKEN = os.environ.get("DESK_BRIDGE_TOKEN", "").strip()
TOKEN_FILE = Path.home() / ".config/desk/bridge-token"
if not TOKEN and TOKEN_FILE.is_file():
    TOKEN = TOKEN_FILE.read_text().strip()
MAX_IMAGE_BYTES = 20 * 1024 * 1024
IMAGE_EXTS = {".png", ".jpg", ".jpeg", ".webp", ".gif"}
BELL_SAMPLE_RATE = 44100
VOICE_SAMPLE_RATE = int(os.environ.get("DESK_VOICE_RATE", "44100"))
VOICE_BITRATE_KBPS = int(os.environ.get("DESK_VOICE_BITRATE_KBPS", "96"))
VOICE_STOP_DRAIN_SECS = 0.18
_VOICE_LOCK = threading.Lock()
_VOICE_PATH: Path | None = None


def voice_start(max_seconds: int) -> tuple[int, dict]:
    global _VOICE_PATH
    if not shutil.which("termux-microphone-record"):
        return 503, {"error": "termux-microphone-record not installed (pkg install termux-api)"}
    limit = max(10, min(300, max_seconds))
    with _VOICE_LOCK:
        if _VOICE_PATH is not None:
            try:
                subprocess.run(
                    ["termux-microphone-record", "-q"],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=3,
                    check=False,
                )
            except subprocess.TimeoutExpired:
                pass
            _VOICE_PATH.unlink(missing_ok=True)
            _VOICE_PATH = None
        out = Path(tempfile.gettempdir()) / f"desk-voice-{int(time.time() * 1000)}.m4a"
        try:
            res = subprocess.run(
                [
                    "termux-microphone-record",
                    "-f",
                    str(out),
                    "-e",
                    "aac",
                    "-r",
                    str(VOICE_SAMPLE_RATE),
                    "-b",
                    str(VOICE_BITRATE_KBPS),
                    "-c",
                    "1",
                    "-l",
                    str(limit),
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
                timeout=4,
                check=False,
            )
        except subprocess.TimeoutExpired:
            return (
                503,
                {
                    "error": "Termux:API app did not respond — install Termux:API (F-Droid/GitHub) and grant Microphone permission"
                },
            )
        if res.returncode != 0:
            err = (res.stderr or "").strip() or "termux-microphone-record failed"
            return 500, {"error": err}
        _VOICE_PATH = out
    return 200, {"ok": True}


def voice_cancel() -> tuple[int, dict]:
    global _VOICE_PATH
    with _VOICE_LOCK:
        if shutil.which("termux-microphone-record"):
            subprocess.run(
                ["termux-microphone-record", "-q"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        if _VOICE_PATH is not None:
            _VOICE_PATH.unlink(missing_ok=True)
            _VOICE_PATH = None
    return 200, {"ok": True}


def voice_stop() -> tuple[int, bytes, str]:
    global _VOICE_PATH
    with _VOICE_LOCK:
        path = _VOICE_PATH
        _VOICE_PATH = None
    if path is None:
        return 404, b'{"error":"no active recording"}', "application/json"
    if shutil.which("termux-microphone-record"):
        # Brief tail drain so tapping MIC right at the end of a sentence doesn't clip the final syllable.
        time.sleep(VOICE_STOP_DRAIN_SECS)
        try:
            subprocess.run(
                ["termux-microphone-record", "-q"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=4,
                check=False,
            )
        except subprocess.TimeoutExpired:
            return 503, b'{"error":"Termux:API app timed out stopping mic"}', "application/json"
    # Wait for Android MediaRecorder to flush the final m4a header/moov atom (size stable across
    # consecutive polls + moov present, with a bounded fallback for exotic containers).
    last_size = -1
    stable_polls = 0
    for _ in range(35):
        time.sleep(0.06)
        try:
            sz = path.stat().st_size
        except OSError:
            continue
        if sz > 0 and sz == last_size:
            stable_polls += 1
            if stable_polls >= 2:
                try:
                    raw_probe = path.read_bytes()
                except OSError:
                    raw_probe = b""
                if b"moov" in raw_probe or stable_polls >= 5:
                    break
        else:
            stable_polls = 0
            last_size = sz
    try:
        data = path.read_bytes()
    except OSError as exc:
        return 500, json.dumps({"error": f"could not read recording: {exc}"}).encode(), "application/json"
    finally:
        path.unlink(missing_ok=True)
    if not data:
        return 500, b'{"error":"empty recording"}', "application/json"
    return 200, data, "audio/mp4"


def _synth_sonar_wav(kind: str, volume: float) -> bytes:
    """Synthesize Desk's gentle sonar chimes (done: E5->B5 glide, waiting: G5 double blip)."""
    vol = max(0.05, min(2.0, volume))
    n_samples = int(BELL_SAMPLE_RATE * 0.55)
    pcm = bytearray(n_samples * 2)
    for i in range(n_samples):
        t = i / BELL_SAMPLE_RATE
        sample = 0.0
        if kind == "waiting":
            # Two soft G5 (784 Hz) blips at 0.03s and 0.21s
            for start in (0.03, 0.21):
                dt = t - start
                if 0.0 <= dt < 0.14:
                    env = math.sin(math.pi * min(1.0, dt / 0.015)) * math.exp(-dt * 18.0)
                    sample += 0.26 * env * math.sin(2.0 * math.pi * 784.0 * dt)
        else:
            # Subtle rising two-note sonar glide (E5 659 Hz -> B5 988 Hz)
            for start, freq, dur in ((0.03, 659.25, 0.22), (0.14, 987.77, 0.34)):
                dt = t - start
                if 0.0 <= dt < dur:
                    env = math.sin(math.pi * min(1.0, dt / 0.018)) * math.exp(-dt * 9.0)
                    sample += 0.22 * env * math.sin(2.0 * math.pi * freq * dt)
        val = max(-32767, min(32767, int(sample * vol * 32767.0)))
        struct.pack_into("<h", pcm, i * 2, val)

    buf = io.BytesIO()
    with wave.open(buf, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(BELL_SAMPLE_RATE)
        wf.writeframes(pcm)
    return buf.getvalue()


def play_bell_on_android(kind: str, volume: float) -> str:
    vol_tag = round(max(0.05, min(2.0, volume)) * 100)
    wav_path = Path(tempfile.gettempdir()) / f"desk-android-bell-{kind}-v{vol_tag}.wav"
    if not wav_path.is_file():
        tmp = wav_path.with_suffix(".tmp")
        tmp.write_bytes(_synth_sonar_wav(kind, volume))
        tmp.replace(wav_path)

    for cmd, label in (
        (["play-audio", str(wav_path)], "play-audio"),
        (["termux-media-player", "play", str(wav_path)], "termux-media-player"),
        (["mpv", "--no-video", "--really-quiet", str(wav_path)], "mpv"),
        (["termux-vibrate", "-d", "90"], "termux-vibrate"),
    ):
        if shutil.which(cmd[0]):
            subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            return label
    return "none"


def screenshot_dirs() -> list[Path]:
    custom = os.environ.get("DESK_SCREENSHOT_DIR", "").strip()
    dirs: list[Path] = []
    if custom:
        dirs.append(Path(custom).expanduser())
    home = Path.home()
    dirs.extend(
        [
            Path("/sdcard/Pictures/Screenshots"),
            Path("/sdcard/DCIM/Screenshots"),
            home / "storage" / "pictures" / "Screenshots",
            home / "storage" / "dcim" / "Screenshots",
            home / "storage" / "shared" / "Pictures" / "Screenshots",
            home / "storage" / "shared" / "DCIM" / "Screenshots",
        ]
    )
    seen: set[Path] = set()
    out: list[Path] = []
    for d in dirs:
        try:
            resolved = d.resolve()
        except OSError:
            resolved = d
        if resolved not in seen and d.is_dir():
            seen.add(resolved)
            out.append(d)
    return out


def find_latest_screenshot() -> Path | None:
    best_path: Path | None = None
    best_mtime = -1.0
    for d in screenshot_dirs():
        try:
            entries = list(d.iterdir())
        except OSError:
            continue
        for entry in entries:
            if (
                entry.name.startswith(".")
                or not entry.is_file()
                or entry.suffix.lower() not in IMAGE_EXTS
            ):
                continue
            try:
                st = entry.stat()
            except OSError:
                continue
            if st.st_size <= 0 or st.st_size > MAX_IMAGE_BYTES:
                continue
            if st.st_mtime > best_mtime:
                best_mtime = st.st_mtime
                best_path = entry
    return best_path


def detect_device_name() -> str:
    explicit = os.environ.get("DESK_BRIDGE_DEVICE", "").strip()
    if explicit:
        return explicit
    if shutil.which("getprop"):
        try:
            proc = subprocess.run(
                ["getprop", "ro.product.model"],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=1.0,
                check=False,
            )
            model = proc.stdout.strip()
            if model:
                return model
        except (OSError, subprocess.SubprocessError):
            pass
    try:
        return socket.gethostname()
    except OSError:
        return "android"


DEVICE_NAME = detect_device_name()


def open_url_on_android(url: str) -> tuple[bool, str]:
    """Open an http(s) URL on Android via termux-open-url, falling back to termux-open."""
    commands = [
        ["termux-open-url", url],
        ["termux-open", "--view", url],
    ]
    last_err = "no Termux URL opener installed"
    for cmd in commands:
        if not shutil.which(cmd[0]):
            continue
        try:
            proc = subprocess.run(
                cmd,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=2.0,
                check=False,
            )
        except subprocess.TimeoutExpired:
            # Activity launch can still complete after am takes >2s on cold ART startup.
            return True, ""
        except OSError as exc:
            last_err = f"{cmd[0]} failed: {exc}"
            continue
        combined = f"{proc.stdout}\n{proc.stderr}".strip()
        lower = combined.lower()
        has_am_error = (
            "error:" in lower
            or "exception" in lower
            or "permission denial" in lower
            or "activity not started" in lower
        )
        if proc.returncode == 0 and not has_am_error:
            return True, ""
        last_err = f"{cmd[0]} exited {proc.returncode}: {combined or 'unknown error'}"
    return False, last_err


class _ReuseThreadingHTTPServer(http.server.ThreadingHTTPServer):
    allow_reuse_address = True


class BridgeHandler(http.server.BaseHTTPRequestHandler):
    def _authorized(self) -> bool:
        if not TOKEN:
            return os.environ.get("DESK_BRIDGE_ALLOW_UNPAIRED") == "1"
        got = self.headers.get("X-Desk-Token", "")
        return hmac.compare_digest(got, TOKEN)

    def _send_json(self, code: int, payload: dict) -> None:
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        if not self._authorized():
            self._send_json(403, {"error": "unauthorized"})
            return
        if self.path == "/health":
            self._send_json(200, {"ok": True, "device": DEVICE_NAME})
            return
        if self.path == "/latest-screenshot":
            shot = find_latest_screenshot()
            if shot is None:
                self._send_json(404, {"error": "no screenshots found (run termux-setup-storage?)"})
                return
            try:
                data = shot.read_bytes()
            except OSError as exc:
                self._send_json(500, {"error": f"could not read screenshot: {exc}"})
                return
            ctype, _ = mimetypes.guess_type(shot.name)
            self.send_response(200)
            self.send_header("Content-Type", ctype or "application/octet-stream")
            self.send_header("X-Filename", shot.name)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        self._send_json(404, {"error": "not found"})

    def do_POST(self) -> None:
        if not self._authorized():
            self._send_json(403, {"error": "unauthorized"})
            return
        if self.path not in ("/open", "/bell", "/voice/start", "/voice/stop", "/voice/cancel"):
            self._send_json(404, {"error": "not found"})
            return
        ctype = (self.headers.get("Content-Type") or "").split(";", 1)[0].strip().lower()
        if ctype != "application/json":
            self._send_json(415, {"error": "Content-Type must be application/json"})
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            length = 0
        if length <= 0 or length > 16384:
            self._send_json(400, {"error": "invalid body length"})
            return
        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._send_json(400, {"error": "invalid json"})
            return
        if not isinstance(payload, dict):
            self._send_json(400, {"error": "json body must be an object"})
            return
        if self.path == "/voice/start":
            try:
                max_secs = int(payload.get("max_seconds", 120))
            except (TypeError, ValueError):
                max_secs = 120
            code, res = voice_start(max_secs)
            self._send_json(code, res)
            return
        if self.path == "/voice/cancel":
            code, res = voice_cancel()
            self._send_json(code, res)
            return
        if self.path == "/voice/stop":
            code, data, mime = voice_stop()
            self.send_response(code)
            self.send_header("Content-Type", mime)
            if code == 200:
                self.send_header("X-Voice-Sample-Rate", str(VOICE_SAMPLE_RATE))
                self.send_header("X-Voice-Bitrate-Kbps", str(VOICE_BITRATE_KBPS))
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if self.path == "/bell":
            kind = str(payload.get("kind", "done")).strip().lower()
            if kind not in ("done", "waiting"):
                kind = "done"
            try:
                volume = float(payload.get("volume", 1.0))
            except (TypeError, ValueError):
                volume = 1.0
            player = play_bell_on_android(kind, volume)
            if player == "none":
                self._send_json(503, {"error": "no audio player (pkg install play-audio)"})
                return
            self._send_json(200, {"ok": True, "player": player})
            return
        url = str(payload.get("url", "")).strip()
        if not url.startswith(("http://", "https://")) or any(
            ord(c) < 32 for c in url
        ):
            self._send_json(400, {"error": "only http(s) URLs are allowed"})
            return
        ok, err = open_url_on_android(url)
        if not ok:
            self._send_json(500, {"error": err})
            return
        self._send_json(200, {"ok": True, "device": DEVICE_NAME})

    def log_message(self, fmt: str, *args: object) -> None:
        sys.stderr.write(f"[desk-bridge] {fmt % args}\n")


def main() -> int:
    if not TOKEN and os.environ.get("DESK_BRIDGE_ALLOW_UNPAIRED") != "1":
        sys.stderr.write("Run termux-setup.sh or set DESK_BRIDGE_TOKEN before starting the bridge.\n")
        return 1
    srv = _ReuseThreadingHTTPServer((HOST, PORT), BridgeHandler)
    sys.stderr.write(f"[desk-bridge] listening on http://{HOST}:{PORT} (device={DEVICE_NAME})\n")
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        srv.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
