#!/usr/bin/env python3
"""Opt-in headless Chrome zero-port CDP-pipe + real private-desktop input probe.

Designed to run inside a freshly started `private-desktop/start` session:

    private-desktop/start DIR --size 960x720 -- \
        python3 private-desktop/chrome_probe.py --session DIR --cua /path/to/cua

Exit codes:
    0   Probe passed (2x rAF, real OS click delivered -> DOM event.isTrusted === true).
    1   Probe failed (timeout, bad CDP frame, missing rAF, wrong focus, untrusted click,
        browser crash / sandbox refusal, or invalid explicit browser path).
    77  Skipped (no Chrome/Chromium binary found when auto-detecting).
"""

from __future__ import annotations

import argparse
import base64
import errno
import fcntl
import json
import os
import secrets
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from itertools import count
from pathlib import Path
from typing import Any, Callable

SKIP_EXIT = 77
MAX_FRAME_BYTES = 1 << 20  # 1 MiB cap per NUL-delimited CDP frame
MAX_MCP_LINE_BYTES = 16 << 20
DEFAULT_TIMEOUT_S = 20.0
RAF_TIMEOUT_MS = 3000
CLICK_VERIFY_TIMEOUT_S = 2.0
FOCUS_TIMEOUT_S = 5.0
BROWSER_CLOSE_TIMEOUT_S = 3.0

BROWSER_CANDIDATES = (
    "google-chrome-stable",
    "google-chrome",
    "chromium",
    "chromium-browser",
)


class ProbeError(RuntimeError):
    """Raised on any probe contract, protocol, or verification failure."""


def _ensure_default_sigchld() -> None:
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)


def _set_nonblocking(fd: int) -> None:
    flags = fcntl.fcntl(fd, fcntl.F_GETFL)
    fcntl.fcntl(fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)


def _read_file_tail(file_obj: Any, *, max_chars: int = 2000, max_bytes: int = 8192) -> str:
    """Read at most `max_bytes` from the end of `file_obj` via `os.pread` without mutating its offset."""
    if file_obj is None:
        return ""
    try:
        fd = file_obj.fileno()
        size = os.fstat(fd).st_size
        if size <= 0:
            return ""
        read_len = min(size, max_bytes)
        offset = max(0, size - read_len)
        data = os.pread(fd, read_len, offset)
    except (OSError, ValueError):
        return ""
    text = data.decode("utf-8", errors="replace").strip()
    return text[-max_chars:] if len(text) > max_chars else text


def _waitid_no_reap(pid: int) -> tuple[str, int | None]:
    """Inspect direct child `pid` via waitid(WNOWAIT) without reaping it.

    Returns:
      - ("live", None): child is still running
      - ("zombie", code): child exited, still unreaped in kernel (PGID pinned!)
      - ("lost", None): ChildProcessError (already reaped / not our child)
    """
    try:
        res = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    except ChildProcessError:
        return "lost", None
    if res is None:
        return "live", None
    if res.si_code == os.CLD_EXITED:
        return "zombie", res.si_status
    return "zombie", 128 + res.si_status


def _pgid_has_live_members(pgid: int, *, proc_root: Path = Path("/proc")) -> bool:
    """Return True if any non-zombie task owned by current UID remains in process group `pgid`."""
    uid = os.getuid()
    want_pgrp = str(pgid).encode("ascii")
    try:
        entries = os.listdir(proc_root)
    except OSError:
        return True
    for name in entries:
        if not name.isdigit():
            continue
        pdir = proc_root / name
        try:
            if os.stat(pdir).st_uid != uid:
                continue
            fd = os.open(pdir / "stat", os.O_RDONLY | os.O_CLOEXEC)
            try:
                raw = os.read(fd, 16384)
            finally:
                os.close(fd)
        except OSError:
            continue
        idx = raw.rfind(b")")
        if idx < 0:
            continue
        fields = raw[idx + 1 :].split()
        if len(fields) >= 3 and fields[2] == want_pgrp and fields[0] != b"Z":
            return True
    return False


def terminate_pinned_group(
    proc: subprocess.Popen[Any],
    *,
    grace_s: float = 1.0,
    kill_wait_s: float = 2.0,
    live_members_fn: Callable[[int], bool] = _pgid_has_live_members,
) -> bool:
    """Terminate and reap an owned process group while keeping the leader pinned
    until group cleanup completes. Returns True iff every group member exited and
    the leader was cleanly reaped."""
    if proc.returncode is not None:
        return not live_members_fn(proc.pid)

    state, _ = _waitid_no_reap(proc.pid)
    if state == "lost":
        proc.returncode = 0
        return False

    pgid = proc.pid
    if state == "live" or live_members_fn(pgid):
        try:
            os.killpg(pgid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        term_end = time.monotonic() + max(0.02, grace_s)
        while time.monotonic() < term_end:
            state, _ = _waitid_no_reap(pgid)
            if state == "lost":
                proc.returncode = 0
                return False
            if state == "zombie" and not live_members_fn(pgid):
                break
            time.sleep(0.02)

    state, _ = _waitid_no_reap(pgid)
    if state == "lost":
        proc.returncode = 0
        return False

    if state == "live" or live_members_fn(pgid):
        try:
            os.killpg(pgid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        kill_end = time.monotonic() + max(0.05, kill_wait_s)
        while time.monotonic() < kill_end:
            state, _ = _waitid_no_reap(pgid)
            if state == "lost":
                proc.returncode = 0
                return False
            if state == "zombie" and not live_members_fn(pgid):
                break
            time.sleep(0.02)

    state, _ = _waitid_no_reap(pgid)
    if state != "zombie" or live_members_fn(pgid):
        return False

    try:
        res = os.waitid(os.P_PID, pgid, os.WEXITED | os.WNOHANG)
    except ChildProcessError:
        proc.returncode = 0
        return False
    if res is None:
        return False
    proc.returncode = res.si_status if res.si_code == os.CLD_EXITED else -res.si_status
    return True


def cleanup_profile_dir(profile_dir: Path, *, clean: bool) -> bool:
    """Remove `profile_dir` only when browser group exit is confirmed."""
    if not clean:
        print(
            f"chrome probe: retaining profile {profile_dir} because browser group exit was not confirmed",
            file=sys.stderr,
        )
        return False
    shutil.rmtree(profile_dir, ignore_errors=True)
    return True


def find_browser(
    explicit: str | None = None,
    env: dict[str, str] | None = None,
) -> str | None:
    """Resolve Chrome/Chromium executable path.

    - Explicit `--browser` or `KMSCUA_TEST_CHROME` must be an executable path
      (`KMSCUA_TEST_CHROME` must be absolute) or ProbeError is raised.
    - Otherwise searches PATH; returns None if unavailable (caller skips).
    """
    env_map = os.environ if env is None else env
    if explicit is not None:
        p = Path(explicit)
        if not (p.is_file() and os.access(p, os.X_OK)):
            raise ProbeError(f"explicit browser is not an executable file: {explicit}")
        return str(p)

    env_browser = env_map.get("KMSCUA_TEST_CHROME")
    if env_browser is not None:
        p = Path(env_browser)
        if not p.is_absolute() or not (p.is_file() and os.access(p, os.X_OK)):
            raise ProbeError(
                f"KMSCUA_TEST_CHROME must be an absolute executable path: {env_browser!r}"
            )
        return str(p)

    search_path = env_map.get("PATH")
    for name in BROWSER_CANDIDATES:
        found = shutil.which(name, path=search_path)
        if found:
            return found
    return None


def resolve_ozone(choice: str, env: dict[str, str] | None = None) -> str:
    if choice in ("wayland", "x11"):
        return choice
    if choice != "auto":
        raise ProbeError(f"invalid ozone platform: {choice!r}")
    env_map = os.environ if env is None else env
    # Inside private-desktop/start, DISPLAY is only set when --xwayland is active.
    return "x11" if env_map.get("DISPLAY") else "wayland"


def build_chrome_argv(browser: str, profile_dir: str | Path, ozone: str) -> list[str]:
    """Build Chromium argv using zero-port FDs 3/4 CDP pipe and fresh profile."""
    prof = Path(profile_dir)
    if not str(profile_dir) or not prof.is_absolute():
        raise ProbeError("profile_dir must be a non-empty absolute path")
    if ozone not in ("wayland", "x11"):
        raise ProbeError(f"unsupported ozone platform: {ozone!r}")

    argv = [
        browser,
        "--remote-debugging-pipe",
        f"--user-data-dir={prof}",
        f"--ozone-platform={ozone}",
        "--disable-background-networking",
        "--no-first-run",
        "--no-default-browser-check",
        "--force-device-scale-factor=1",
        "--disable-features=WebAssemblyTrapHandler",
        "about:blank",
    ]
    for flag in argv[1:]:
        if flag == "--remote-debugging-port" or flag.startswith("--remote-debugging-port="):
            raise ProbeError(f"forbidden TCP debug flag in argv: {flag}")
        if flag == "--no-sandbox":
            raise ProbeError("forbidden --no-sandbox flag in argv")
        if flag == "--password-store" or flag.startswith("--password-store="):
            raise ProbeError(f"forbidden --password-store flag in argv: {flag}")
    return argv


class CdpPipe:
    """Zero-port NUL-delimited JSON-RPC client over Chrome FDs 3 (in) and 4 (out)."""

    def __init__(
        self,
        r_fd: int,
        w_fd: int,
        *,
        proc: subprocess.Popen[bytes] | None = None,
        log_file: Any = None,
        deadline: float | None = None,
        max_frame_bytes: int = MAX_FRAME_BYTES,
    ):
        self._r_fd: int | None = r_fd
        self._w_fd: int | None = w_fd
        self.proc = proc
        self._log_file = log_file
        self.deadline = deadline if deadline is not None else (time.monotonic() + DEFAULT_TIMEOUT_S)
        self.max_frame_bytes = max_frame_bytes
        self._pending = bytearray()
        self._seq = 0
        self.session_id: str | None = None
        _set_nonblocking(r_fd)
        _set_nonblocking(w_fd)

    @classmethod
    def launch(
        cls,
        argv: list[str],
        env: dict[str, str],
        *,
        deadline: float | None = None,
        on_spawn: Callable[[subprocess.Popen[bytes]], None] | None = None,
        on_post_spawn_cleanup: Callable[[bool], None] | None = None,
    ) -> "CdpPipe":
        _ensure_default_sigchld()
        log_file = tempfile.TemporaryFile()
        trampoline = ["sh", "-c", 'exec "$@" 3<&0 4>&1 </dev/null >/dev/null', "sh", *argv]
        try:
            proc = subprocess.Popen(
                trampoline,
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=log_file,
                start_new_session=True,
            )
        except OSError as exc:
            log_file.close()
            raise ProbeError(f"failed to launch browser: {exc}") from exc
        if on_spawn is not None:
            on_spawn(proc)
        try:
            assert proc.stdin is not None and proc.stdout is not None
            return cls(
                proc.stdout.fileno(),
                proc.stdin.fileno(),
                proc=proc,
                log_file=log_file,
                deadline=deadline,
            )
        except BaseException:
            for stream in (proc.stdin, proc.stdout):
                if stream is not None:
                    try:
                        stream.close()
                    except OSError:
                        pass
            try:
                clean = terminate_pinned_group(proc)
            except BaseException:
                clean = False
            if on_post_spawn_cleanup is not None:
                on_post_spawn_cleanup(clean)
            try:
                log_file.close()
            except OSError:
                pass
            raise

    def stderr_tail(self, limit: int = 2000) -> str:
        return _read_file_tail(self._log_file, max_chars=limit)

    def _wait_leader_zombie_no_reap(self, wait_s: float = 0.5) -> int | None:
        if self.proc is None:
            return None
        end = time.monotonic() + wait_s
        while True:
            state, code = _waitid_no_reap(self.proc.pid)
            if state == "zombie":
                return code
            if state == "lost" or time.monotonic() >= end:
                return None
            time.sleep(0.02)

    def _effective_deadline(self, timeout: float | None) -> float:
        if timeout is None:
            return self.deadline
        return min(self.deadline, time.monotonic() + timeout)

    def _write_all(self, payload: bytes, deadline: float) -> None:
        if self._w_fd is None:
            raise ProbeError("CDP write pipe is closed")
        view = memoryview(payload)
        sent = 0
        while sent < len(view):
            left = deadline - time.monotonic()
            if left <= 0:
                raise ProbeError("CDP write timed out (browser pipe hung)")
            _, writable, _ = select.select([], [self._w_fd], [], left)
            if not writable:
                raise ProbeError("CDP write timed out (browser pipe hung)")
            try:
                n = os.write(self._w_fd, view[sent:])
            except BlockingIOError:
                continue
            except OSError as exc:
                self._wait_leader_zombie_no_reap(0.5)
                tail = self.stderr_tail()
                suffix = f"\nbrowser stderr:\n{tail}" if tail else ""
                raise ProbeError(f"CDP write failed: {exc}{suffix}") from exc
            if n <= 0:
                raise ProbeError("CDP write returned 0 bytes")
            sent += n

    def _read_message(self, deadline: float) -> dict[str, Any]:
        if self._r_fd is None:
            raise ProbeError("CDP read pipe is closed")
        while True:
            nul = self._pending.find(b"\0")
            if nul != -1:
                if nul > self.max_frame_bytes:
                    raise ProbeError(f"CDP frame exceeds {self.max_frame_bytes} byte limit")
                raw = bytes(self._pending[:nul])
                del self._pending[: nul + 1]
                try:
                    msg = json.loads(raw.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                    raise ProbeError(f"malformed CDP JSON frame: {exc}") from exc
                if not isinstance(msg, dict):
                    raise ProbeError(f"expected JSON object CDP frame, got {type(msg).__name__}")
                return msg

            if len(self._pending) > self.max_frame_bytes:
                raise ProbeError(f"CDP frame exceeds {self.max_frame_bytes} byte limit without NUL")

            left = deadline - time.monotonic()
            if left <= 0:
                tail = self.stderr_tail()
                suffix = f"\nbrowser stderr:\n{tail}" if tail else ""
                raise ProbeError(f"CDP read timed out{suffix}")
            readable, _, _ = select.select([self._r_fd], [], [], left)
            if not readable:
                tail = self.stderr_tail()
                suffix = f"\nbrowser stderr:\n{tail}" if tail else ""
                raise ProbeError(f"CDP read timed out{suffix}")
            try:
                chunk = os.read(self._r_fd, min(65536, self.max_frame_bytes + 1 - len(self._pending)))
            except BlockingIOError:
                continue
            except OSError as exc:
                if exc.errno == errno.EINTR:
                    continue
                raise ProbeError(f"CDP read failed: {exc}") from exc
            if not chunk:
                rc = self._wait_leader_zombie_no_reap(0.5)
                tail = self.stderr_tail()
                suffix = f"\nbrowser stderr:\n{tail}" if tail else ""
                raise ProbeError(f"browser exited (rc={rc}) before CDP reply{suffix}")
            self._pending.extend(chunk)

    def call(
        self,
        method: str,
        *,
        timeout: float | None = None,
        browser_level: bool = False,
        **params: Any,
    ) -> dict[str, Any]:
        self._seq += 1
        seq = self._seq
        expected_session = None if browser_level else self.session_id
        msg: dict[str, Any] = {"id": seq, "method": method, "params": params}
        if expected_session is not None:
            msg["sessionId"] = expected_session
        wire = json.dumps(msg, separators=(",", ":")).encode("utf-8") + b"\0"
        deadline = self._effective_deadline(timeout)
        self._write_all(wire, deadline)

        while True:
            reply = self._read_message(deadline)
            if "id" not in reply:
                continue  # skip unsolicited CDP events
            if reply.get("id") != seq:
                continue
            if expected_session is None:
                if "sessionId" in reply and reply["sessionId"] is not None:
                    continue
            elif reply.get("sessionId") != expected_session:
                continue
            if "error" in reply:
                raise ProbeError(f"CDP {method} error: {reply['error']}")
            result = reply.get("result")
            if not isinstance(result, dict):
                raise ProbeError(f"CDP {method} missing dict result: {reply!r}")
            return result

    def evaluate(
        self,
        expression: str,
        *,
        await_promise: bool = False,
        timeout: float | None = None,
    ) -> Any:
        res = self.call(
            "Runtime.evaluate",
            expression=expression,
            awaitPromise=await_promise,
            returnByValue=True,
            timeout=timeout,
        )
        if "exceptionDetails" in res:
            raise ProbeError(f"JS exception during Runtime.evaluate: {res['exceptionDetails']}")
        remote = res.get("result")
        if not isinstance(remote, dict):
            raise ProbeError(f"unexpected Runtime.evaluate payload: {res!r}")
        return remote.get("value")

    def _close_pipes(self) -> None:
        if self.proc is not None:
            for stream in (self.proc.stdin, self.proc.stdout):
                if stream is not None:
                    try:
                        stream.close()
                    except OSError:
                        pass
            self._r_fd = None
            self._w_fd = None
        else:
            for attr in ("_w_fd", "_r_fd"):
                fd = getattr(self, attr)
                if fd is not None:
                    try:
                        os.close(fd)
                    except OSError:
                        pass
                    setattr(self, attr, None)

    def close(self) -> bool:
        clean = True
        try:
            if self.proc is not None and self._w_fd is not None:
                state, _ = _waitid_no_reap(self.proc.pid)
                if state == "live":
                    try:
                        self.call(
                            "Browser.close",
                            browser_level=True,
                            timeout=BROWSER_CLOSE_TIMEOUT_S,
                        )
                    except ProbeError:
                        pass
            self._close_pipes()
            if self.proc is not None:
                wait_end = time.monotonic() + 1.0
                while time.monotonic() < wait_end:
                    st, _ = _waitid_no_reap(self.proc.pid)
                    if st != "live" and not _pgid_has_live_members(self.proc.pid):
                        break
                    time.sleep(0.02)
                clean = terminate_pinned_group(self.proc)
        finally:
            self._close_pipes()
            if self._log_file is not None:
                try:
                    self._log_file.close()
                except OSError:
                    pass
                self._log_file = None
        return clean


class CuaMcpClient:
    """Minimal non-blocking stdio JSON-RPC client for `cua --private DIR mcp`."""

    def __init__(self, cua_path: str, session_dir: Path, deadline: float):
        _ensure_default_sigchld()
        self.deadline = deadline
        self._r_fd: int | None = None
        self._w_fd: int | None = None
        self._buf = bytearray()
        self._ids = count(1)
        self._err_file: Any = tempfile.TemporaryFile()
        try:
            self.proc = subprocess.Popen(
                [cua_path, "--private", str(session_dir), "mcp"],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=self._err_file,
                start_new_session=True,
            )
        except OSError as exc:
            self._err_file.close()
            self._err_file = None
            raise ProbeError(f"failed to launch cua mcp: {exc}") from exc

        try:
            assert self.proc.stdin is not None and self.proc.stdout is not None
            self._r_fd = self.proc.stdout.fileno()
            self._w_fd = self.proc.stdin.fileno()
            _set_nonblocking(self._r_fd)
            _set_nonblocking(self._w_fd)
            self._rpc(
                "initialize",
                {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "kmscua-chrome-probe", "version": "1"},
                },
                next(self._ids),
            )
            self._rpc("notifications/initialized", {})
        except BaseException:
            self.close()
            raise

    def _stderr_tail(self, limit: int = 2000) -> str:
        return _read_file_tail(self._err_file, max_chars=limit)

    def _write_all(self, payload: bytes) -> None:
        if self._w_fd is None:
            raise ProbeError("cua mcp stdin is closed")
        view = memoryview(payload)
        sent = 0
        while sent < len(view):
            left = self.deadline - time.monotonic()
            if left <= 0:
                raise ProbeError("cua mcp write timed out")
            _, writable, _ = select.select([], [self._w_fd], [], left)
            if not writable:
                raise ProbeError("cua mcp write timed out")
            try:
                n = os.write(self._w_fd, view[sent:])
            except BlockingIOError:
                continue
            except OSError as exc:
                raise ProbeError(f"cua mcp write failed: {exc}") from exc
            if n <= 0:
                raise ProbeError("cua mcp stdin closed unexpectedly")
            sent += n

    def _read_line(self, method: str) -> bytes:
        if self._r_fd is None:
            raise ProbeError("cua mcp stdout is closed")
        while True:
            nl = self._buf.find(b"\n")
            if nl != -1:
                line = bytes(self._buf[:nl])
                del self._buf[: nl + 1]
                return line
            if len(self._buf) > MAX_MCP_LINE_BYTES:
                raise ProbeError(f"cua mcp reply exceeded {MAX_MCP_LINE_BYTES} bytes on {method}")
            left = self.deadline - time.monotonic()
            if left <= 0:
                raise ProbeError(f"cua mcp timed out waiting for {method}")
            readable, _, _ = select.select([self._r_fd], [], [], left)
            if not readable:
                raise ProbeError(f"cua mcp timed out waiting for {method}")
            try:
                chunk = os.read(self._r_fd, min(65536, MAX_MCP_LINE_BYTES + 1 - len(self._buf)))
            except BlockingIOError:
                continue
            except OSError as exc:
                if exc.errno == errno.EINTR:
                    continue
                raise ProbeError(f"cua mcp read failed on {method}: {exc}") from exc
            if not chunk:
                err = self._stderr_tail()
                raise ProbeError(f"cua mcp exited on {method}: {err}")
            self._buf.extend(chunk)

    def _rpc(self, method: str, params: dict[str, Any], ident: int | None = None) -> Any:
        req: dict[str, Any] = {"jsonrpc": "2.0", "method": method, "params": params}
        if ident is not None:
            req["id"] = ident
        self._write_all(json.dumps(req, separators=(",", ":")).encode("utf-8") + b"\n")
        if ident is None:
            return None
        while True:
            raw_line = self._read_line(method)
            if not raw_line.strip():
                continue
            try:
                resp = json.loads(raw_line.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise ProbeError(f"malformed cua mcp JSON on {method}: {exc}") from exc
            if resp.get("id") != ident:
                continue
            if "error" in resp:
                raise ProbeError(f"cua mcp error on {method}: {resp['error']}")
            return resp["result"]

    def call_tool(self, name: str, **arguments: Any) -> dict[str, Any]:
        res = self._rpc("tools/call", {"name": name, "arguments": arguments}, next(self._ids))
        if res.get("isError"):
            raise ProbeError(f"cua mcp tool {name} returned error: {res}")
        return res

    def close(self) -> None:
        try:
            if self.proc.stdin is not None:
                try:
                    self.proc.stdin.close()
                except OSError:
                    pass
            wait_end = time.monotonic() + 2.0
            while time.monotonic() < wait_end:
                st, _ = _waitid_no_reap(self.proc.pid)
                if st != "live" and not _pgid_has_live_members(self.proc.pid):
                    break
                time.sleep(0.02)
            terminate_pinned_group(self.proc, grace_s=1.0, kill_wait_s=1.5)
        finally:
            if self.proc.stdout is not None:
                try:
                    self.proc.stdout.close()
                except OSError:
                    pass
            if self._err_file is not None:
                try:
                    self._err_file.close()
                except OSError:
                    pass
                self._err_file = None


def _run_control(control_path: Path, session_dir: Path, *args: str, timeout: float = 5.0) -> bytes:
    proc = subprocess.run(
        [sys.executable, str(control_path), str(session_dir), *args],
        capture_output=True,
        timeout=max(0.5, timeout),
        check=False,
    )
    if proc.returncode != 0:
        msg = proc.stderr.decode(errors="replace").strip() or f"exit {proc.returncode}"
        raise ProbeError(f"control {' '.join(args)} failed: {msg}")
    return proc.stdout


def _setup_probe_page_js(probe_title: str) -> str:
    title_json = json.dumps(probe_title)
    return f"""
new Promise(resolve => {{
  const probeTitle = {title_json};
  document.title = probeTitle;
  document.documentElement.style.cssText = 'margin:0;padding:0;width:100%;height:100%;overflow:hidden;';
  document.body.style.cssText = 'margin:0;padding:0;width:100vw;height:100vh;overflow:hidden;background:#0d3b66;';
  document.body.innerHTML =
    '<button id="probe-target" style="position:fixed;inset:0;width:100vw;height:100vh;margin:0;padding:0;border:0;background:#f4d35e;color:#111;font-size:32px;font-weight:700;cursor:pointer;">KMSCUA CHROME PROBE</button>';

  window.__probe = {{ clicks: 0, trustedClicks: 0 }};
  window.__clicked = null;

  const btn = document.getElementById('probe-target');
  btn.addEventListener('click', e => {{
    window.__probe.clicks += 1;
    if (e.isTrusted) {{
      window.__probe.trustedClicks += 1;
      document.title = probeTitle + ':clicked';
      btn.style.background = '#2ec4b6';
    }}
    window.__clicked = {{
      isTrusted: Boolean(e.isTrusted),
      clientX: Math.round(e.clientX),
      clientY: Math.round(e.clientY),
      button: e.button,
      count: window.__probe.clicks,
    }};
  }});

  let settled = false;
  const finish = (ok, frames, reason) => {{
    if (settled) return;
    settled = true;
    resolve({{
      ok,
      frames,
      reason,
      innerWidth: window.innerWidth,
      innerHeight: window.innerHeight,
    }});
  }};

  const timer = setTimeout(() => finish(false, 0, 'fewer than two animation frames in {RAF_TIMEOUT_MS}ms'), {RAF_TIMEOUT_MS});
  const waitLoaded = document.readyState === 'complete'
    ? Promise.resolve()
    : new Promise(r => window.addEventListener('load', () => r(), {{ once: true }}));
  const waitFonts = document.fonts && document.fonts.ready ? document.fonts.ready : Promise.resolve();

  Promise.all([waitLoaded, waitFonts]).then(() => {{
    requestAnimationFrame(() => {{
      requestAnimationFrame(() => {{
        clearTimeout(timer);
        finish(true, 2, 'ok');
      }});
    }});
  }});
}})
"""


def verify_raf_result(raf: Any) -> None:
    if not isinstance(raf, dict) or not raf.get("ok") or int(raf.get("frames", 0)) < 2:
        reason = raf.get("reason") if isinstance(raf, dict) else repr(raf)
        raise ProbeError(f"animation frame pacing failed: {reason}")
    if int(raf.get("innerWidth", 0)) <= 0 or int(raf.get("innerHeight", 0)) <= 0:
        raise ProbeError(f"browser viewport did not lay out: {raf!r}")


def verify_focus_matches(
    fetch_focus: Callable[[], dict[str, Any] | str],
    expected_title: str,
    deadline: float,
) -> dict[str, Any] | str:
    last: dict[str, Any] | str = ""
    while True:
        if time.monotonic() >= deadline:
            raise ProbeError(f"wrong focus: expected title containing {expected_title!r}, got {last!r}")
        last = fetch_focus()
        if isinstance(last, dict):
            title = str(last.get("title") or "")
            if expected_title in title and "id" in last:
                return last
        elif expected_title in str(last):
            return last
        if time.monotonic() >= deadline:
            raise ProbeError(f"wrong focus: expected title containing {expected_title!r}, got {last!r}")
        time.sleep(0.05)


def verify_click_state(probe: Any, clicked: Any) -> dict[str, Any]:
    if not isinstance(probe, dict) or not isinstance(clicked, dict):
        raise ProbeError(f"missing click state: probe={probe!r}, clicked={clicked!r}")
    clicks = probe.get("clicks")
    trusted = probe.get("trustedClicks")
    if clicks != 1 or trusted != 1 or clicked.get("isTrusted") is not True:
        raise ProbeError(
            f"expected exactly 1 trusted DOM click, got probe={probe!r}, clicked={clicked!r}"
        )
    return clicked


def run_probe(
    session_dir: Path,
    *,
    cua_path: str | None = None,
    browser_path: str | None = None,
    control_path: Path | None = None,
    ozone_choice: str = "auto",
    timeout_s: float = DEFAULT_TIMEOUT_S,
) -> dict[str, Any]:
    browser = find_browser(browser_path)
    if browser is None:
        raise SystemExit(SKIP_EXIT)

    if cua_path is not None:
        if not (Path(cua_path).is_file() and os.access(cua_path, os.X_OK)):
            raise ProbeError(f"cua binary is not executable: {cua_path}")

    resolved_control = control_path or (Path(__file__).resolve().parent / "control")
    if cua_path is None and not resolved_control.is_file():
        raise ProbeError(f"control helper not found at {resolved_control} and --cua not supplied")

    ozone = resolve_ozone(ozone_choice)
    deadline = time.monotonic() + timeout_s
    probe_title = f"kmscua-chrome-probe-{secrets.token_hex(6)}"

    # Fresh non-default profile (mandatory for Chrome 136+ --remote-debugging-pipe).
    old_umask = os.umask(0o077)
    try:
        profile_dir = Path(tempfile.mkdtemp(prefix="kmscua-chrome-probe-"))
    finally:
        os.umask(old_umask)

    cdp: CdpPipe | None = None
    mcp: CuaMcpClient | None = None
    browser_spawned = False
    browser_clean = False

    def _mark_spawned(_proc: subprocess.Popen[bytes]) -> None:
        nonlocal browser_spawned, browser_clean
        browser_spawned = True
        browser_clean = False

    def _record_launch_cleanup(clean: bool) -> None:
        nonlocal browser_clean
        browser_clean = clean

    try:
        argv = build_chrome_argv(browser, profile_dir, ozone)
        cdp = CdpPipe.launch(
            argv,
            dict(os.environ),
            deadline=deadline,
            on_spawn=_mark_spawned,
            on_post_spawn_cleanup=_record_launch_cleanup,
        )

        ver = cdp.call("Browser.getVersion", browser_level=True)
        targets = cdp.call("Target.getTargets", browser_level=True).get("targetInfos", [])
        page_targets = [t for t in targets if t.get("type") == "page"]
        if page_targets:
            target_id = page_targets[0]["targetId"]
        else:
            target_id = cdp.call("Target.createTarget", browser_level=True, url="about:blank")["targetId"]

        cdp.call("Target.activateTarget", browser_level=True, targetId=target_id)
        attached = cdp.call("Target.attachToTarget", browser_level=True, targetId=target_id, flatten=True)
        cdp.session_id = attached["sessionId"]

        raf = cdp.evaluate(
            _setup_probe_page_js(probe_title),
            await_promise=True,
            timeout=max(0.1, min(RAF_TIMEOUT_MS / 1000.0 + 2.0, deadline - time.monotonic())),
        )
        verify_raf_result(raf)

        focus_deadline = min(deadline, time.monotonic() + FOCUS_TIMEOUT_S)
        click_xy: tuple[int, int]
        focused_after: str | dict[str, Any]

        if cua_path is not None:
            mcp = CuaMcpClient(cua_path, session_dir, deadline=deadline)
            shot = mcp.call_tool("screenshot")
            img = next((c for c in shot.get("content", []) if c.get("type") == "image"), None)
            if img is None:
                raise ProbeError(f"cua mcp screenshot returned no image: {shot!r}")
            png = base64.b64decode(img["data"])
            if not png.startswith(b"\x89PNG\r\n\x1a\n") or len(png) < 24:
                raise ProbeError("cua mcp screenshot did not return a valid PNG")
            shot_w, shot_h = struct.unpack(">II", png[16:24])
            if shot_w <= 0 or shot_h <= 0:
                raise ProbeError(f"invalid screenshot geometry: {shot_w}x{shot_h}")

            verify_focus_matches(
                lambda: mcp.call_tool("get_focused")["content"][0].get("text", ""),
                probe_title,
                focus_deadline,
            )
            click_xy = (shot_w // 2, shot_h // 2)
            mcp.call_tool("click", x=click_xy[0], y=click_xy[1])
        else:
            info = json.loads(
                _run_control(resolved_control, session_dir, "info", timeout=deadline - time.monotonic())
            )
            w, h = int(info["width"]), int(info["height"])
            focus = verify_focus_matches(
                lambda: json.loads(
                    _run_control(
                        resolved_control, session_dir, "focus", timeout=deadline - time.monotonic()
                    )
                ),
                probe_title,
                focus_deadline,
            )
            assert isinstance(focus, dict)
            click_xy = (w // 2, h // 2)
            _run_control(
                resolved_control,
                session_dir,
                "guard",
                str(focus["id"]),
                "click",
                str(click_xy[0]),
                str(click_xy[1]),
                timeout=deadline - time.monotonic(),
            )

        # Read DOM click state via CDP within 2s (single click, never retried), passing remaining budget.
        verify_deadline = min(deadline, time.monotonic() + CLICK_VERIFY_TIMEOUT_S)
        last_state: tuple[Any, Any] = (None, None)
        clicked: dict[str, Any] | None = None
        while True:
            rem = verify_deadline - time.monotonic()
            if rem <= 0:
                verify_click_state(*last_state)
            state = cdp.evaluate(
                "({ probe: window.__probe, clicked: window.__clicked })",
                timeout=rem,
            )
            probe_val = state.get("probe") if isinstance(state, dict) else None
            clicked_val = state.get("clicked") if isinstance(state, dict) else None
            last_state = (probe_val, clicked_val)
            if isinstance(probe_val, dict) and probe_val.get("clicks", 0) > 0:
                clicked = verify_click_state(probe_val, clicked_val)
                break
            if time.monotonic() >= verify_deadline:
                verify_click_state(*last_state)
            time.sleep(min(0.05, max(0.005, verify_deadline - time.monotonic())))

        if mcp is not None:
            focused_after = verify_focus_matches(
                lambda: mcp.call_tool("get_focused")["content"][0].get("text", ""),
                f"{probe_title}:clicked",
                min(deadline, time.monotonic() + 2.0),
            )
        else:
            focused_after = verify_focus_matches(
                lambda: json.loads(
                    _run_control(
                        resolved_control, session_dir, "focus", timeout=deadline - time.monotonic()
                    )
                ),
                f"{probe_title}:clicked",
                min(deadline, time.monotonic() + 2.0),
            )

        return {
            "ok": True,
            "browser": ver.get("product", browser),
            "ozone": ozone,
            "driver": "cua-mcp" if mcp is not None else "control-guard",
            "click": {"x": click_xy[0], "y": click_xy[1]},
            "clicked": clicked,
            "focused_after": focused_after,
        }
    finally:
        cleanup_err: BaseException | None = None
        try:
            if mcp is not None:
                mcp.close()
        except BaseException as exc:
            cleanup_err = exc
        try:
            if cdp is not None:
                browser_clean = cdp.close()
            elif not browser_spawned:
                browser_clean = True
        except BaseException as exc:
            browser_clean = False
            cleanup_err = cleanup_err or exc
        cleanup_profile_dir(profile_dir, clean=browser_clean)
        if sys.exc_info()[0] is None:
            if cleanup_err is not None:
                raise cleanup_err
            if not browser_clean:
                raise ProbeError("browser process group did not terminate cleanly")


class ChromeProbeUnitTests(unittest.TestCase):
    def test_argv_excludes_remote_debugging_port_no_sandbox_and_password_store(self) -> None:
        for ozone in ("wayland", "x11"):
            argv = build_chrome_argv("/usr/bin/google-chrome-stable", "/tmp/probe-prof", ozone)
            self.assertIn("--remote-debugging-pipe", argv)
            self.assertIn("--user-data-dir=/tmp/probe-prof", argv)
            self.assertIn(f"--ozone-platform={ozone}", argv)
            self.assertIn("--disable-features=WebAssemblyTrapHandler", argv)
            self.assertNotIn("--password-store=basic", argv)
            for arg in argv:
                self.assertFalse(arg.startswith("--remote-debugging-port"), arg)
                self.assertFalse(arg.startswith("--password-store"), arg)
                self.assertNotEqual(arg, "--no-sandbox")
        with self.assertRaises(ProbeError):
            build_chrome_argv("/usr/bin/chrome", "relative/profile", "wayland")

    def test_browser_discovery_missing_and_invalid_env(self) -> None:
        self.assertIsNone(find_browser(env={"PATH": "/nonexistent-kmscua-bin"}))
        with self.assertRaises(ProbeError):
            find_browser(env={"KMSCUA_TEST_CHROME": "relative-chrome"})
        with self.assertRaises(ProbeError):
            find_browser(explicit="/nonexistent-kmscua-chrome")
        # Invalid KMSCUA_TEST_CHROME must fail closed even when PATH has a valid browser candidate!
        with tempfile.TemporaryDirectory() as td:
            stub = Path(td) / "google-chrome-stable"
            stub.write_text("#!/bin/sh\nexit 0\n")
            stub.chmod(0o755)
            self.assertEqual(find_browser(env={"PATH": td}), str(stub))
            with self.assertRaises(ProbeError):
                find_browser(env={"PATH": td, "KMSCUA_TEST_CHROME": "/nonexistent-override-chrome"})

    def test_split_coalesced_replies_and_events_and_session_match(self) -> None:
        c2s_r, c2s_w = os.pipe()
        s2c_r, s2c_w = os.pipe()
        cdp = CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 5.0)
        try:
            cdp.session_id = "sess-A"
            payload = (
                b'{"method":"Page.loadEventFired","params":{}}\0'
                b'{"id":1,"sessionId":"sess-OTHER","result":{"wrong":true}}\0'
                b'{"id":1,"sessionId":"sess-A","result":{"ok":1}}\0'
                b'{"id":2,"sessionId":"sess-A","result":{"ok":2}}\0'
            )
            os.write(s2c_w, payload[:25])

            def finish_write() -> None:
                time.sleep(0.03)
                os.write(s2c_w, payload[25:])

            writer = threading.Thread(target=finish_write, daemon=True)
            writer.start()

            r1 = cdp.call("Test.one")
            r2 = cdp.call("Test.two")
            writer.join(timeout=1.0)
            self.assertEqual(r1, {"ok": 1})
            self.assertEqual(r2, {"ok": 2})

            sent = os.read(c2s_r, 4096).split(b"\0")
            self.assertEqual(json.loads(sent[0])["id"], 1)
            self.assertEqual(json.loads(sent[0])["sessionId"], "sess-A")
            self.assertEqual(json.loads(sent[1])["id"], 2)
        finally:
            cdp.close()
            for fd in (c2s_r, s2c_w):
                os.close(fd)

    def test_oversized_frame_rejected(self) -> None:
        c2s_r, c2s_w = os.pipe()
        s2c_r, s2c_w = os.pipe()
        cdp = CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 5.0, max_frame_bytes=64)
        try:
            os.write(s2c_w, b"x" * 100)
            with self.assertRaisesRegex(ProbeError, "byte limit"):
                cdp.call("Test.oversize")
        finally:
            cdp.close()
            for fd in (c2s_r, s2c_w):
                os.close(fd)

    def test_hung_write_pipe_times_out(self) -> None:
        c2s_r, c2s_w = os.pipe()
        s2c_r, s2c_w = os.pipe()
        _set_nonblocking(c2s_w)
        while True:
            try:
                os.write(c2s_w, b"A" * 4096)
            except BlockingIOError:
                break
        cdp = CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 0.15)
        try:
            with self.assertRaisesRegex(ProbeError, "timed out"):
                cdp.call("Test.hungWrite")
        finally:
            cdp.close()
            for fd in (c2s_r, s2c_w):
                os.close(fd)

    def test_failed_spawn_and_sandbox_refusal_reports_stderr(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            fake = Path(td) / "fake-chrome"
            fake.write_text("#!/bin/sh\necho 'No usable sandbox! Update your kernel' >&2\nexit 1\n")
            fake.chmod(0o755)
            cdp = CdpPipe.launch([str(fake)], dict(os.environ), deadline=time.monotonic() + 5.0)
            try:
                with self.assertRaisesRegex(ProbeError, "No usable sandbox"):
                    cdp.call("Browser.getVersion", browser_level=True)
            finally:
                cdp.close()

    def test_cua_mcp_partial_line_and_undrained_stderr_times_out_and_cleans_up(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            pid_file = Path(td) / "mcp.pid"
            fake_cua = Path(td) / "fake-cua"
            fake_cua.write_text(
                f"#!{sys.executable}\n"
                "import os, sys, time\n"
                f"open({str(pid_file)!r}, 'w').write(str(os.getpid()))\n"
                "sys.stderr.write('E' * 262144)\n"
                "sys.stderr.flush()\n"
                "sys.stdout.write('{\"jsonrpc\":\"2.0\"')\n"
                "sys.stdout.flush()\n"
                "time.sleep(30)\n"
            )
            fake_cua.chmod(0o755)
            t0 = time.monotonic()
            with self.assertRaisesRegex(ProbeError, "timed out"):
                CuaMcpClient(str(fake_cua), Path(td), deadline=t0 + 0.25)
            self.assertLess(time.monotonic() - t0, 3.0)
            self.assertTrue(pid_file.is_file())
            spawned_pid = int(pid_file.read_text().strip())
            self.assertFalse(Path(f"/proc/{spawned_pid}").exists())

    def test_leader_exits_ahead_of_term_resistant_child_and_profile_retention(self) -> None:
        _ensure_default_sigchld()
        with tempfile.TemporaryDirectory() as td:
            prof = Path(td) / "profile"
            prof.mkdir()
            (prof / "Cookies").write_text("in-use")
            child_pid_file = Path(td) / "child.pid"
            script = (
                "import os, signal, time\n"
                "pid = os.fork()\n"
                "if pid > 0:\n"
                "    os._exit(0)\n"
                "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                f"open({str(child_pid_file)!r}, 'w').write(str(os.getpid()))\n"
                "time.sleep(30)\n"
            )
            proc = subprocess.Popen(
                [sys.executable, "-c", script],
                start_new_session=True,
            )
            try:
                until = time.monotonic() + 3.0
                while not child_pid_file.is_file() or not child_pid_file.read_text().strip():
                    self.assertLess(time.monotonic(), until)
                    time.sleep(0.01)
                child_pid = int(child_pid_file.read_text().strip())
                # Wait until leader is already a zombie while resistant child stays alive in pgid.
                while _waitid_no_reap(proc.pid)[0] != "zombie":
                    self.assertLess(time.monotonic(), until)
                    time.sleep(0.01)
                self.assertTrue(Path(f"/proc/{child_pid}").exists())

                # Uncertain exit retains profile directory untouched.
                self.assertFalse(cleanup_profile_dir(prof, clean=False))
                self.assertTrue((prof / "Cookies").is_file())

                # Pinned group cleanup kills the resistant child before reaping the zombie leader!
                clean = terminate_pinned_group(proc, grace_s=0.1, kill_wait_s=1.0)
                self.assertTrue(clean)
                self.assertFalse(Path(f"/proc/{child_pid}").exists())
                self.assertIsNotNone(proc.returncode)
                self.assertTrue(cleanup_profile_dir(prof, clean=clean))
                self.assertFalse(prof.exists())
            finally:
                if proc.returncode is None:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    proc.wait(timeout=1.0)

    def test_large_stderr_tail_uses_bounded_pread_without_mutating_offset(self) -> None:
        with tempfile.TemporaryFile() as tf:
            prefix = b"X" * (1 << 20)
            marker = b"\nTAIL_SENTINEL_98765\n"
            os.write(tf.fileno(), prefix + marker)
            pos_before = os.lseek(tf.fileno(), 0, os.SEEK_CUR)
            pread_lengths: list[int] = []
            orig_pread = os.pread

            def wrapped_pread(fd: int, n: int, off: int) -> bytes:
                pread_lengths.append(n)
                return orig_pread(fd, n, off)

            with unittest.mock.patch("os.pread", side_effect=wrapped_pread):
                tail = _read_file_tail(tf, max_chars=2000, max_bytes=8192)
            pos_after = os.lseek(tf.fileno(), 0, os.SEEK_CUR)
            self.assertEqual(pos_before, pos_after)
            self.assertEqual(pread_lengths, [8192])
            self.assertIn("TAIL_SENTINEL_98765", tail)

    def test_failed_post_spawn_setup_terminates_browser_and_retains_profile_if_uncertain(self) -> None:
        import unittest.mock

        with tempfile.TemporaryDirectory() as td:
            prof = Path(td) / "live-prof"
            prof.mkdir()
            (prof / "SingletonLock").write_text("active")
            fake_chrome = Path(td) / "fake-chrome"
            fake_chrome.write_text("#!/bin/sh\nsleep 30\n")
            fake_chrome.chmod(0o755)

            # 1. If post-spawn `_set_nonblocking` fails AND group termination is uncertain (False),
            # `run_probe` MUST retain `profile_dir`!
            with (
                unittest.mock.patch("tempfile.mkdtemp", return_value=str(prof)),
                unittest.mock.patch.object(
                    sys.modules[__name__], "_set_nonblocking", side_effect=OSError("nb boom")
                ),
                unittest.mock.patch.object(
                    sys.modules[__name__], "terminate_pinned_group", return_value=False
                ) as mock_term,
            ):
                orig_popen = subprocess.Popen
                spawned: list[subprocess.Popen[Any]] = []

                def track_popen(*args: Any, **kwargs: Any) -> subprocess.Popen[Any]:
                    p = orig_popen(*args, **kwargs)
                    spawned.append(p)
                    return p

                with unittest.mock.patch("subprocess.Popen", side_effect=track_popen):
                    with self.assertRaisesRegex(OSError, "nb boom"):
                        run_probe(Path(td), browser_path=str(fake_chrome), control_path=Path(__file__))
                self.assertEqual(mock_term.call_count, 1)
                self.assertTrue((prof / "SingletonLock").is_file(), "profile deleted while browser alive!")
                for p in spawned:
                    try:
                        os.killpg(p.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    p.wait(timeout=1.0)

    def test_no_raf_fails(self) -> None:
        with self.assertRaisesRegex(ProbeError, "animation frame"):
            verify_raf_result({"ok": False, "frames": 0, "reason": "fewer than two animation frames in 3000ms"})

    def test_wrong_focus_fails(self) -> None:
        with self.assertRaisesRegex(ProbeError, "wrong focus"):
            verify_focus_matches(
                lambda: {"id": 9, "title": "Unrelated Window"},
                "kmscua-chrome-probe-abc",
                time.monotonic() + 0.05,
            )

    def test_synthetic_dom_click_fails(self) -> None:
        with self.assertRaisesRegex(ProbeError, "trusted DOM click"):
            verify_click_state(
                {"clicks": 1, "trustedClicks": 0},
                {"isTrusted": False, "clientX": 10, "clientY": 10, "button": 0, "count": 1},
            )
        ok = verify_click_state(
            {"clicks": 1, "trustedClicks": 1},
            {"isTrusted": True, "clientX": 480, "clientY": 360, "button": 0, "count": 1},
        )
        self.assertTrue(ok["isTrusted"])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Zero-port Chrome CDP-pipe + real private-desktop input smoke probe."
    )
    parser.add_argument("--session", type=Path, help="private-desktop session directory")
    parser.add_argument("--cua", default=None, help="path to cua binary (drives click via MCP)")
    parser.add_argument("--browser", default=None, help="path to Chrome/Chromium binary")
    parser.add_argument("--control", type=Path, default=None, help="path to private-desktop/control")
    parser.add_argument(
        "--ozone",
        choices=("auto", "wayland", "x11"),
        default="auto",
        help="Chromium ozone platform (default: x11 when DISPLAY is set, else wayland)",
    )
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S, help="overall deadline in seconds")
    parser.add_argument("--self-test", action="store_true", help="run offline unit tests and exit")
    args = parser.parse_args(argv)

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(ChromeProbeUnitTests)
        runner = unittest.TextTestRunner(verbosity=2)
        result = runner.run(suite)
        return 0 if result.wasSuccessful() else 1

    if args.session is None:
        parser.error("--session DIR is required unless --self-test is passed")

    try:
        summary = run_probe(
            args.session,
            cua_path=args.cua,
            browser_path=args.browser,
            control_path=args.control,
            ozone_choice=args.ozone,
            timeout_s=args.timeout,
        )
    except SystemExit as exc:
        if exc.code == SKIP_EXIT:
            print(
                "chrome probe skipped: no google-chrome-stable, google-chrome, or chromium found in PATH",
                file=sys.stderr,
            )
        raise
    except ProbeError as exc:
        print(f"chrome probe failed: {exc}", file=sys.stderr)
        return 1

    print(json.dumps(summary))
    return 0


if __name__ == "__main__":
    sys.exit(main())
