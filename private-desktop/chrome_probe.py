#!/usr/bin/env python3
"""Opt-in headless Chrome zero-port CDP-pipe + real private-desktop input probe.

Exit codes: 0 passed, 1 failed, 77 skipped (no Chrome/Chromium found when auto-detecting).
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
import time
import unittest
from itertools import count
from pathlib import Path
from typing import Any, Callable

SKIP_EXIT = 77
MAX_FRAME_BYTES = 1 << 20
MAX_MCP_LINE_BYTES = 16 << 20
DEFAULT_TIMEOUT_S = 20.0
RAF_TIMEOUT_MS = 3000
CLICK_VERIFY_TIMEOUT_S = 2.0
FOCUS_TIMEOUT_S = 5.0
BROWSER_CLOSE_TIMEOUT_S = 3.0
BROWSER_CANDIDATES = ("google-chrome-stable", "google-chrome", "chromium", "chromium-browser")


class ProbeError(RuntimeError):
    """Raised on any probe contract, protocol, or verification failure."""


def _ensure_default_sigchld() -> None:
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)


def _set_nonblocking(fd: int) -> None:
    fcntl.fcntl(fd, fcntl.F_SETFL, fcntl.fcntl(fd, fcntl.F_GETFL) | os.O_NONBLOCK)


def _read_file_tail(file_obj: Any, *, max_chars: int = 2000, max_bytes: int = 8192) -> str:
    if file_obj is None:
        return ""
    try:
        fd = file_obj.fileno()
        size = os.fstat(fd).st_size
        if size <= 0:
            return ""
        read_len = min(size, max_bytes)
        data = os.pread(fd, read_len, max(0, size - read_len))
    except (OSError, ValueError):
        return ""
    text = data.decode("utf-8", errors="replace").strip()
    return text[-max_chars:] if len(text) > max_chars else text


def _waitid_no_reap(pid: int) -> tuple[str, int | None]:
    try:
        res = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    except ChildProcessError:
        return "lost", None
    if res is None:
        return "live", None
    return "zombie", (res.si_status if res.si_code == os.CLD_EXITED else 128 + res.si_status)


def _pgid_has_live_members(pgid: int, *, proc_root: Path = Path("/proc")) -> bool:
    uid, want_pgrp = os.getuid(), str(pgid).encode("ascii")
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
        if (idx := raw.rfind(b")")) >= 0:
            fields = raw[idx + 1 :].split()
            if len(fields) >= 3 and fields[2] == want_pgrp and fields[0] != b"Z":
                return True
    return False


def terminate_pinned_group(
    proc: subprocess.Popen[Any], *, grace_s: float = 1.0, kill_wait_s: float = 2.0,
    live_members_fn: Callable[[int], bool] = _pgid_has_live_members,
) -> bool:
    if proc.returncode is not None:
        return not live_members_fn(proc.pid)
    pgid = proc.pid
    for sig, wait_s in ((signal.SIGTERM, max(0.02, grace_s)), (signal.SIGKILL, max(0.05, kill_wait_s))):
        state, _ = _waitid_no_reap(pgid)
        if state == "lost":
            proc.returncode = 0
            return False
        if state == "live" or live_members_fn(pgid):
            try:
                os.killpg(pgid, sig)
            except ProcessLookupError:
                pass
            end = time.monotonic() + wait_s
            while time.monotonic() < end:
                state, _ = _waitid_no_reap(pgid)
                if state == "lost":
                    proc.returncode = 0
                    return False
                if state == "zombie" and not live_members_fn(pgid):
                    break
                time.sleep(0.02)
    if _waitid_no_reap(pgid)[0] != "zombie" or live_members_fn(pgid):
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
    if not clean:
        print(f"chrome probe: retaining profile {profile_dir} because browser group exit was not confirmed", file=sys.stderr)
        return False
    shutil.rmtree(profile_dir, ignore_errors=True)
    return True


def find_browser(explicit: str | None = None, env: dict[str, str] | None = None) -> str | None:
    env_map = os.environ if env is None else env
    if explicit is not None:
        p = Path(explicit)
        if not (p.is_file() and os.access(p, os.X_OK)):
            raise ProbeError(f"explicit browser is not an executable file: {explicit}")
        return str(p)
    if (env_browser := env_map.get("KMSCUA_TEST_CHROME")) is not None:
        p = Path(env_browser)
        if not p.is_absolute() or not (p.is_file() and os.access(p, os.X_OK)):
            raise ProbeError(f"KMSCUA_TEST_CHROME must be an absolute executable path: {env_browser!r}")
        return str(p)
    for name in BROWSER_CANDIDATES:
        if found := shutil.which(name, path=env_map.get("PATH")):
            return found
    return None


def resolve_ozone(choice: str, env: dict[str, str] | None = None) -> str:
    if choice in ("wayland", "x11"):
        return choice
    if choice != "auto":
        raise ProbeError(f"invalid ozone platform: {choice!r}")
    return "x11" if (os.environ if env is None else env).get("DISPLAY") else "wayland"


def build_chrome_argv(browser: str, profile_dir: str | Path, ozone: str) -> list[str]:
    prof = Path(profile_dir)
    if not str(profile_dir) or not prof.is_absolute():
        raise ProbeError("profile_dir must be a non-empty absolute path")
    if ozone not in ("wayland", "x11"):
        raise ProbeError(f"unsupported ozone platform: {ozone!r}")
    argv = [
        browser, "--remote-debugging-pipe", f"--user-data-dir={prof}", f"--ozone-platform={ozone}",
        "--disable-background-networking", "--no-first-run", "--no-default-browser-check",
        "--force-device-scale-factor=1", "--disable-features=WebAssemblyTrapHandler", "about:blank",
    ]
    for flag in argv[1:]:
        if flag == "--no-sandbox" or flag.startswith("--remote-debugging-port") or flag.startswith("--password-store"):
            raise ProbeError(f"forbidden browser flag in argv: {flag}")
    return argv


class _PipeIO:
    """Shared non-blocking delimited pipe I/O for NUL-framed CDP and newline-framed MCP."""

    def __init__(self, r_fd: int, w_fd: int, *, label: str, max_bytes: int, on_err: Callable[[], str]) -> None:
        self.r_fd: int | None = r_fd
        self.w_fd: int | None = w_fd
        self.label, self.max_bytes, self._on_err = label, max_bytes, on_err
        self._buf = bytearray()
        _set_nonblocking(r_fd)
        _set_nonblocking(w_fd)

    def write_all(self, payload: bytes, deadline: float) -> None:
        if self.w_fd is None:
            raise ProbeError(f"{self.label} write pipe is closed")
        view, sent = memoryview(payload), 0
        while sent < len(view):
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([], [self.w_fd], [], left)[1]:
                raise ProbeError(f"{self.label} write timed out")
            try:
                n = os.write(self.w_fd, view[sent:])
            except BlockingIOError:
                continue
            except OSError as exc:
                raise ProbeError(f"{self.label} write failed: {exc}{self._on_err()}") from exc
            if n <= 0:
                raise ProbeError(f"{self.label} write closed unexpectedly")
            sent += n

    def read_delimited(self, delim: bytes, deadline: float, context: str = "") -> bytes:
        if self.r_fd is None:
            raise ProbeError(f"{self.label} read pipe is closed")
        while True:
            if (idx := self._buf.find(delim)) != -1:
                if idx > self.max_bytes:
                    raise ProbeError(f"{self.label} frame exceeds {self.max_bytes} byte limit")
                frame = bytes(self._buf[:idx])
                del self._buf[: idx + len(delim)]
                return frame
            if len(self._buf) > self.max_bytes:
                raise ProbeError(f"{self.label} frame exceeds {self.max_bytes} byte limit")
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self.r_fd], [], [], left)[0]:
                raise ProbeError(f"{self.label} read timed out{context}{self._on_err()}")
            try:
                chunk = os.read(self.r_fd, min(65536, self.max_bytes + 1 - len(self._buf)))
            except BlockingIOError:
                continue
            except OSError as exc:
                if exc.errno == errno.EINTR:
                    continue
                raise ProbeError(f"{self.label} read failed{context}: {exc}") from exc
            if not chunk:
                raise ProbeError(f"{self.label} exited before reply{context}{self._on_err()}")
            self._buf.extend(chunk)


class CdpPipe:
    """Zero-port NUL-delimited JSON-RPC client over Chrome FDs 3 (in) and 4 (out)."""

    def __init__(self, r_fd: int, w_fd: int, *, proc: subprocess.Popen[bytes] | None = None, log_file: Any = None, deadline: float | None = None, max_frame_bytes: int = MAX_FRAME_BYTES) -> None:
        self.proc, self._log_file = proc, log_file
        self.deadline = (time.monotonic() + DEFAULT_TIMEOUT_S) if deadline is None else deadline
        self._seq = 0
        self.session_id: str | None = None
        self._io = _PipeIO(r_fd, w_fd, label="CDP", max_bytes=max_frame_bytes, on_err=self._err_suffix)

    def _err_suffix(self) -> str:
        rc = self._wait_zombie(0.5) if self.proc is not None else None
        tail = _read_file_tail(self._log_file)
        parts = ([f" (rc={rc})"] if rc is not None else []) + ([f"\nbrowser stderr:\n{tail}"] if tail else [])
        return "".join(parts)

    def _wait_zombie(self, wait_s: float = 0.5) -> int | None:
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

    @classmethod
    def launch(
        cls, argv: list[str], env: dict[str, str], *, deadline: float | None = None,
        on_spawn: Callable[[subprocess.Popen[bytes]], None] | None = None,
        on_post_spawn_cleanup: Callable[[bool], None] | None = None,
    ) -> "CdpPipe":
        _ensure_default_sigchld()
        log_file = tempfile.TemporaryFile()
        try:
            proc = subprocess.Popen(["sh", "-c", 'exec "$@" 3<&0 4>&1 </dev/null >/dev/null', "sh", *argv], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log_file, start_new_session=True)
        except OSError as exc:
            log_file.close()
            raise ProbeError(f"failed to launch browser: {exc}") from exc
        if on_spawn is not None:
            on_spawn(proc)
        try:
            assert proc.stdin is not None and proc.stdout is not None
            return cls(proc.stdout.fileno(), proc.stdin.fileno(), proc=proc, log_file=log_file, deadline=deadline)
        except BaseException:
            for s in (proc.stdin, proc.stdout):
                if s is not None:
                    try:
                        s.close()
                    except OSError:
                        pass
            try:
                clean = terminate_pinned_group(proc)
            except BaseException:
                clean = False
            if on_post_spawn_cleanup is not None:
                on_post_spawn_cleanup(clean)
            log_file.close()
            raise

    def call(self, method: str, *, timeout: float | None = None, browser_level: bool = False, **params: Any) -> dict[str, Any]:
        self._seq += 1
        seq, exp_sess = self._seq, (None if browser_level else self.session_id)
        msg: dict[str, Any] = {"id": seq, "method": method, "params": params}
        if exp_sess is not None:
            msg["sessionId"] = exp_sess
        dl = self.deadline if timeout is None else min(self.deadline, time.monotonic() + timeout)
        self._io.write_all(json.dumps(msg, separators=(",", ":")).encode("utf-8") + b"\0", dl)
        while True:
            raw = self._io.read_delimited(b"\0", dl)
            try:
                reply = json.loads(raw.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise ProbeError(f"malformed CDP JSON frame: {exc}") from exc
            if not isinstance(reply, dict):
                raise ProbeError(f"expected JSON object CDP frame, got {type(reply).__name__}")
            if reply.get("id") != seq or (exp_sess is None and reply.get("sessionId") is not None) or (exp_sess is not None and reply.get("sessionId") != exp_sess):
                continue
            if "error" in reply:
                raise ProbeError(f"CDP {method} error: {reply['error']}")
            if not isinstance(result := reply.get("result"), dict):
                raise ProbeError(f"CDP {method} missing dict result: {reply!r}")
            return result

    def evaluate(self, expression: str, *, await_promise: bool = False, timeout: float | None = None) -> Any:
        res = self.call("Runtime.evaluate", expression=expression, awaitPromise=await_promise, returnByValue=True, timeout=timeout)
        if "exceptionDetails" in res:
            raise ProbeError(f"JS exception during Runtime.evaluate: {res['exceptionDetails']}")
        if not isinstance(remote := res.get("result"), dict):
            raise ProbeError(f"unexpected Runtime.evaluate payload: {res!r}")
        return remote.get("value")

    def _close_pipes(self) -> None:
        if self.proc is not None:
            for s in (self.proc.stdin, self.proc.stdout):
                if s is not None:
                    try:
                        s.close()
                    except OSError:
                        pass
            self._io.r_fd = self._io.w_fd = None
        else:
            for attr in ("w_fd", "r_fd"):
                if (fd := getattr(self._io, attr)) is not None:
                    try:
                        os.close(fd)
                    except OSError:
                        pass
                    setattr(self._io, attr, None)

    def close(self) -> bool:
        clean = True
        try:
            if self.proc is not None and self._io.w_fd is not None and _waitid_no_reap(self.proc.pid)[0] == "live":
                try:
                    self.call("Browser.close", browser_level=True, timeout=BROWSER_CLOSE_TIMEOUT_S)
                except ProbeError:
                    pass
            self._close_pipes()
            if self.proc is not None:
                end = time.monotonic() + 1.0
                while time.monotonic() < end and (_waitid_no_reap(self.proc.pid)[0] == "live" or _pgid_has_live_members(self.proc.pid)):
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

    def __init__(self, cua_path: str, session_dir: Path, deadline: float) -> None:
        _ensure_default_sigchld()
        self.deadline, self._ids, self._err_file = deadline, count(1), tempfile.TemporaryFile()
        try:
            self.proc = subprocess.Popen([cua_path, "--private", str(session_dir), "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self._err_file, start_new_session=True)
        except OSError as exc:
            self._err_file.close()
            self._err_file = None
            raise ProbeError(f"failed to launch cua mcp: {exc}") from exc
        try:
            assert self.proc.stdin is not None and self.proc.stdout is not None
            self._io = _PipeIO(self.proc.stdout.fileno(), self.proc.stdin.fileno(), label="cua mcp", max_bytes=MAX_MCP_LINE_BYTES, on_err=lambda: f": {_read_file_tail(self._err_file)}")
            self._rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "kmscua-chrome-probe", "version": "1"}}, next(self._ids))
            self._rpc("notifications/initialized", {})
        except BaseException:
            self.close()
            raise

    def _rpc(self, method: str, params: dict[str, Any], ident: int | None = None) -> Any:
        req: dict[str, Any] = {"jsonrpc": "2.0", "method": method, "params": params}
        if ident is not None:
            req["id"] = ident
        self._io.write_all(json.dumps(req, separators=(",", ":")).encode("utf-8") + b"\n", self.deadline)
        if ident is None:
            return None
        while True:
            raw = self._io.read_delimited(b"\n", self.deadline, context=f" on {method}")
            if not raw.strip():
                continue
            try:
                resp = json.loads(raw.decode("utf-8"))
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
            end = time.monotonic() + 2.0
            while time.monotonic() < end and (_waitid_no_reap(self.proc.pid)[0] == "live" or _pgid_has_live_members(self.proc.pid)):
                time.sleep(0.02)
            terminate_pinned_group(self.proc, grace_s=1.0, kill_wait_s=1.5)
        finally:
            for obj in (self.proc.stdout, self._err_file):
                if obj is not None:
                    try:
                        obj.close()
                    except OSError:
                        pass
            self._err_file = None


def _run_control(control_path: Path, session_dir: Path, *args: str, timeout: float = 5.0) -> bytes:
    proc = subprocess.run([str(control_path), str(session_dir), *args], capture_output=True, timeout=max(0.5, timeout), check=False)
    if proc.returncode != 0:
        raise ProbeError(f"control {' '.join(args)} failed: {proc.stderr.decode(errors='replace').strip() or proc.returncode}")
    return proc.stdout


def _setup_probe_page_js(probe_title: str) -> str:
    return f"""new Promise(resolve => {{
  const probeTitle = {json.dumps(probe_title)};
  document.title = probeTitle;
  document.documentElement.style.cssText = 'margin:0;padding:0;width:100%;height:100%;overflow:hidden;';
  document.body.style.cssText = 'margin:0;padding:0;width:100vw;height:100vh;overflow:hidden;background:#0d3b66;';
  document.body.innerHTML = '<button id="probe-target" style="position:fixed;inset:0;width:100vw;height:100vh;margin:0;padding:0;border:0;background:#f4d35e;color:#111;font-size:32px;font-weight:700;cursor:pointer;">KMSCUA CHROME PROBE</button>';
  window.__probe = {{ clicks: 0, trustedClicks: 0 }}; window.__clicked = null;
  const btn = document.getElementById('probe-target');
  btn.addEventListener('click', e => {{
    window.__probe.clicks += 1;
    if (e.isTrusted) {{ window.__probe.trustedClicks += 1; document.title = probeTitle + ':clicked'; btn.style.background = '#2ec4b6'; }}
    window.__clicked = {{ isTrusted: Boolean(e.isTrusted), clientX: Math.round(e.clientX), clientY: Math.round(e.clientY), button: e.button, count: window.__probe.clicks }};
  }});
  let settled = false;
  const finish = (ok, frames, reason) => {{ if (!settled) {{ settled = true; resolve({{ ok, frames, reason, innerWidth: window.innerWidth, innerHeight: window.innerHeight }}); }} }};
  const timer = setTimeout(() => finish(false, 0, 'fewer than two animation frames in {RAF_TIMEOUT_MS}ms'), {RAF_TIMEOUT_MS});
  const waitLoaded = document.readyState === 'complete' ? Promise.resolve() : new Promise(r => window.addEventListener('load', () => r(), {{ once: true }}));
  const waitFonts = document.fonts && document.fonts.ready ? document.fonts.ready : Promise.resolve();
  Promise.all([waitLoaded, waitFonts]).then(() => requestAnimationFrame(() => requestAnimationFrame(() => {{ clearTimeout(timer); finish(true, 2, 'ok'); }})));
}})"""


def verify_raf_result(raf: Any) -> None:
    if not isinstance(raf, dict) or not raf.get("ok") or int(raf.get("frames", 0)) < 2:
        raise ProbeError(f"animation frame pacing failed: {raf.get('reason') if isinstance(raf, dict) else repr(raf)}")
    if int(raf.get("innerWidth", 0)) <= 0 or int(raf.get("innerHeight", 0)) <= 0:
        raise ProbeError(f"browser viewport did not lay out: {raf!r}")


def verify_focus_matches(fetch_focus: Callable[[], dict[str, Any] | str], expected_title: str, deadline: float) -> dict[str, Any] | str:
    last: dict[str, Any] | str = ""
    while True:
        if time.monotonic() >= deadline:
            raise ProbeError(f"wrong focus: expected title containing {expected_title!r}, got {last!r}")
        last = fetch_focus()
        if (isinstance(last, dict) and expected_title in str(last.get("title") or "") and "id" in last) or (not isinstance(last, dict) and expected_title in str(last)):
            return last
        if time.monotonic() >= deadline:
            raise ProbeError(f"wrong focus: expected title containing {expected_title!r}, got {last!r}")
        time.sleep(0.05)


def verify_click_state(probe: Any, clicked: Any) -> dict[str, Any]:
    if not isinstance(probe, dict) or not isinstance(clicked, dict) or probe.get("clicks") != 1 or probe.get("trustedClicks") != 1 or clicked.get("isTrusted") is not True:
        raise ProbeError(f"expected exactly 1 trusted DOM click, got probe={probe!r}, clicked={clicked!r}")
    return clicked


def run_probe(session_dir: Path, *, cua_path: str | None = None, browser_path: str | None = None, control_path: Path | None = None, ozone_choice: str = "auto", timeout_s: float = DEFAULT_TIMEOUT_S) -> dict[str, Any]:
    browser = find_browser(browser_path)
    if browser is None:
        raise SystemExit(SKIP_EXIT)
    if cua_path is not None and not (Path(cua_path).is_file() and os.access(cua_path, os.X_OK)):
        raise ProbeError(f"cua binary is not executable: {cua_path}")
    resolved_control = control_path or (Path(__file__).resolve().parent / "control")
    if cua_path is None and not resolved_control.is_file():
        raise ProbeError(f"control helper not found at {resolved_control} and --cua not supplied")
    ozone, deadline, probe_title = resolve_ozone(ozone_choice), time.monotonic() + timeout_s, f"kmscua-chrome-probe-{secrets.token_hex(6)}"
    old_umask = os.umask(0o077)
    try:
        profile_dir = Path(tempfile.mkdtemp(prefix="kmscua-chrome-probe-"))
    finally:
        os.umask(old_umask)
    cdp: CdpPipe | None = None
    mcp: CuaMcpClient | None = None
    browser_spawned = browser_clean = False

    def _on_spawn(_p) -> None:
        nonlocal browser_spawned, browser_clean
        browser_spawned, browser_clean = True, False

    def _on_cleanup(clean: bool) -> None:
        nonlocal browser_clean
        browser_clean = clean

    try:
        cdp = CdpPipe.launch(build_chrome_argv(browser, profile_dir, ozone), dict(os.environ), deadline=deadline, on_spawn=_on_spawn, on_post_spawn_cleanup=_on_cleanup)
        ver = cdp.call("Browser.getVersion", browser_level=True)
        pages = [t for t in cdp.call("Target.getTargets", browser_level=True).get("targetInfos", []) if t.get("type") == "page"]
        tid = pages[0]["targetId"] if pages else cdp.call("Target.createTarget", browser_level=True, url="about:blank")["targetId"]
        cdp.call("Target.activateTarget", browser_level=True, targetId=tid)
        cdp.session_id = cdp.call("Target.attachToTarget", browser_level=True, targetId=tid, flatten=True)["sessionId"]
        verify_raf_result(cdp.evaluate(_setup_probe_page_js(probe_title), await_promise=True, timeout=max(0.1, min(RAF_TIMEOUT_MS / 1000.0 + 2.0, deadline - time.monotonic()))))
        focus_dl = min(deadline, time.monotonic() + FOCUS_TIMEOUT_S)
        if cua_path is not None:
            mcp = CuaMcpClient(cua_path, session_dir, deadline=deadline)
            img = next((c for c in mcp.call_tool("screenshot").get("content", []) if c.get("type") == "image"), None)
            if img is None or not (png := base64.b64decode(img["data"])).startswith(b"\x89PNG\r\n\x1a\n") or len(png) < 24:
                raise ProbeError("cua mcp screenshot did not return a valid PNG")
            shot_w, shot_h = struct.unpack(">II", png[16:24])
            verify_focus_matches(lambda: mcp.call_tool("get_focused")["content"][0].get("text", ""), probe_title, focus_dl)
            click_xy = (shot_w // 2, shot_h // 2)
            mcp.call_tool("click", x=click_xy[0], y=click_xy[1])
        else:
            info = json.loads(_run_control(resolved_control, session_dir, "info", timeout=deadline - time.monotonic()))
            focus = verify_focus_matches(lambda: json.loads(_run_control(resolved_control, session_dir, "focus", timeout=deadline - time.monotonic())), probe_title, focus_dl)
            assert isinstance(focus, dict)
            click_xy = (int(info["width"]) // 2, int(info["height"]) // 2)
            _run_control(resolved_control, session_dir, "guard", str(focus["id"]), "click", str(click_xy[0]), str(click_xy[1]), timeout=deadline - time.monotonic())

        verify_dl = min(deadline, time.monotonic() + CLICK_VERIFY_TIMEOUT_S)
        last_state: tuple[Any, Any] = (None, None)
        while True:
            if (rem := verify_dl - time.monotonic()) <= 0:
                verify_click_state(*last_state)
            st = cdp.evaluate("({ probe: window.__probe, clicked: window.__clicked })", timeout=rem)
            probe_v, clicked_v = (st.get("probe"), st.get("clicked")) if isinstance(st, dict) else (None, None)
            last_state = (probe_v, clicked_v)
            if isinstance(probe_v, dict) and probe_v.get("clicks", 0) > 0:
                clicked = verify_click_state(probe_v, clicked_v)
                break
            if time.monotonic() >= verify_dl:
                verify_click_state(*last_state)
            time.sleep(min(0.05, max(0.005, verify_dl - time.monotonic())))
        fetch_after = (lambda: mcp.call_tool("get_focused")["content"][0].get("text", "")) if mcp else (lambda: json.loads(_run_control(resolved_control, session_dir, "focus", timeout=deadline - time.monotonic())))
        return {"ok": True, "browser": ver.get("product", browser), "ozone": ozone, "driver": "cua-mcp" if mcp else "control-guard", "click": {"x": click_xy[0], "y": click_xy[1]}, "clicked": clicked, "focused_after": verify_focus_matches(fetch_after, f"{probe_title}:clicked", min(deadline, time.monotonic() + 2.0))}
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
            browser_clean, cleanup_err = False, cleanup_err or exc
        cleanup_profile_dir(profile_dir, clean=browser_clean)
        if sys.exc_info()[0] is None:
            if cleanup_err is not None:
                raise cleanup_err
            if not browser_clean:
                raise ProbeError("browser process group did not terminate cleanly")


def _run_self_test() -> int:
    import threading
    from unittest import mock

    cp = sys.modules[__name__]

    class ChromeProbeUnitTests(unittest.TestCase):
        def test_argv_excludes_remote_debugging_port_no_sandbox_and_password_store(self) -> None:
            for ozone in ("wayland", "x11"):
                argv = cp.build_chrome_argv("/usr/bin/google-chrome-stable", "/tmp/probe-prof", ozone)
                self.assertIn("--remote-debugging-pipe", argv)
                self.assertIn("--user-data-dir=/tmp/probe-prof", argv)
                self.assertIn(f"--ozone-platform={ozone}", argv)
                self.assertIn("--disable-features=WebAssemblyTrapHandler", argv)
                for arg in argv:
                    self.assertFalse(arg.startswith("--remote-debugging-port"), arg)
                    self.assertFalse(arg.startswith("--password-store"), arg)
                    self.assertNotEqual(arg, "--no-sandbox")
            with self.assertRaises(cp.ProbeError):
                cp.build_chrome_argv("/usr/bin/chrome", "relative/profile", "wayland")

        def test_browser_discovery_missing_and_invalid_env(self) -> None:
            self.assertIsNone(cp.find_browser(env={"PATH": "/nonexistent-kmscua-bin"}))
            with self.assertRaises(cp.ProbeError):
                cp.find_browser(env={"KMSCUA_TEST_CHROME": "relative-chrome"})
            with self.assertRaises(cp.ProbeError):
                cp.find_browser(explicit="/nonexistent-kmscua-chrome")
            with tempfile.TemporaryDirectory() as td:
                stub = Path(td) / "google-chrome-stable"
                stub.write_text("#!/bin/sh\nexit 0\n")
                stub.chmod(0o755)
                self.assertEqual(cp.find_browser(env={"PATH": td}), str(stub))
                with self.assertRaises(cp.ProbeError):
                    cp.find_browser(env={"PATH": td, "KMSCUA_TEST_CHROME": "/nonexistent-override-chrome"})

        def test_split_coalesced_replies_and_events_and_session_match(self) -> None:
            c2s_r, c2s_w = os.pipe()
            s2c_r, s2c_w = os.pipe()
            cdp = cp.CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 5.0)
            try:
                cdp.session_id = "sess-A"
                payload = (
                    b'{"method":"Page.loadEventFired","params":{}}\0'
                    b'{"id":1,"sessionId":"sess-OTHER","result":{"wrong":true}}\0'
                    b'{"id":1,"sessionId":"sess-A","result":{"ok":1}}\0'
                    b'{"id":2,"sessionId":"sess-A","result":{"ok":2}}\0'
                )
                os.write(s2c_w, payload[:25])
                t = threading.Thread(target=lambda: (time.sleep(0.03), os.write(s2c_w, payload[25:])), daemon=True)
                t.start()
                self.assertEqual(cdp.call("Test.one"), {"ok": 1})
                self.assertEqual(cdp.call("Test.two"), {"ok": 2})
                t.join(timeout=1.0)
                sent = os.read(c2s_r, 4096).split(b"\0")
                self.assertEqual(json.loads(sent[0])["sessionId"], "sess-A")
                self.assertEqual(json.loads(sent[1])["id"], 2)
            finally:
                cdp.close()
                os.close(c2s_r)
                os.close(s2c_w)

        def test_oversized_frame_and_hung_write_rejected(self) -> None:
            c2s_r, c2s_w = os.pipe()
            s2c_r, s2c_w = os.pipe()
            cdp = cp.CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 5.0, max_frame_bytes=64)
            try:
                os.write(s2c_w, b"x" * 100)
                with self.assertRaisesRegex(cp.ProbeError, "byte limit"):
                    cdp.call("Test.oversize")
            finally:
                cdp.close()
                os.close(c2s_r)
                os.close(s2c_w)

            c2s_r, c2s_w = os.pipe()
            s2c_r, s2c_w = os.pipe()
            cp._set_nonblocking(c2s_w)
            while True:
                try:
                    os.write(c2s_w, b"A" * 4096)
                except BlockingIOError:
                    break
            cdp2 = cp.CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 0.15)
            try:
                with self.assertRaisesRegex(cp.ProbeError, "timed out"):
                    cdp2.call("Test.hungWrite")
            finally:
                cdp2.close()
                os.close(c2s_r)
                os.close(s2c_w)

        def test_failed_spawn_reports_stderr(self) -> None:
            with tempfile.TemporaryDirectory() as td:
                fake = Path(td) / "fake-chrome"
                fake.write_text("#!/bin/sh\necho 'No usable sandbox! Update your kernel' >&2\nexit 1\n")
                fake.chmod(0o755)
                cdp = cp.CdpPipe.launch([str(fake)], dict(os.environ), deadline=time.monotonic() + 5.0)
                try:
                    with self.assertRaisesRegex(cp.ProbeError, "No usable sandbox"):
                        cdp.call("Browser.getVersion", browser_level=True)
                finally:
                    cdp.close()

        def test_cua_mcp_partial_line_and_undrained_stderr_times_out_and_cleans_up(self) -> None:
            with tempfile.TemporaryDirectory() as td:
                pid_file = Path(td) / "mcp.pid"
                fake_cua = Path(td) / "fake-cua"
                fake_cua.write_text(
                    f"#!{sys.executable}\nimport os, sys, time\n"
                    f"open({str(pid_file)!r}, 'w').write(str(os.getpid()))\n"
                    "sys.stderr.write('E' * 262144); sys.stderr.flush()\n"
                    "sys.stdout.write('{\"jsonrpc\":\"2.0\"'); sys.stdout.flush()\n"
                    "time.sleep(30)\n"
                )
                fake_cua.chmod(0o755)
                t0 = time.monotonic()
                with self.assertRaisesRegex(cp.ProbeError, "timed out"):
                    cp.CuaMcpClient(str(fake_cua), Path(td), deadline=t0 + 0.25)
                self.assertLess(time.monotonic() - t0, 3.0)
                self.assertFalse(Path(f"/proc/{int(pid_file.read_text().strip())}").exists())

        def test_leader_exits_ahead_of_term_resistant_child_and_profile_retention(self) -> None:
            cp._ensure_default_sigchld()
            with tempfile.TemporaryDirectory() as td:
                prof = Path(td) / "profile"
                prof.mkdir()
                (prof / "Cookies").write_text("in-use")
                child_pid_file = Path(td) / "child.pid"
                script = (
                    "import os, signal, time\n"
                    "if os.fork() > 0: os._exit(0)\n"
                    "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
                    f"open({str(child_pid_file)!r}, 'w').write(str(os.getpid()))\n"
                    "time.sleep(30)\n"
                )
                proc = subprocess.Popen([sys.executable, "-c", script], start_new_session=True)
                try:
                    until = time.monotonic() + 3.0
                    while not child_pid_file.is_file() or not child_pid_file.read_text().strip():
                        self.assertLess(time.monotonic(), until)
                        time.sleep(0.01)
                    child_pid = int(child_pid_file.read_text().strip())
                    while cp._waitid_no_reap(proc.pid)[0] != "zombie":
                        self.assertLess(time.monotonic(), until)
                        time.sleep(0.01)
                    self.assertFalse(cp.cleanup_profile_dir(prof, clean=False))
                    self.assertTrue((prof / "Cookies").is_file())
                    clean = cp.terminate_pinned_group(proc, grace_s=0.1, kill_wait_s=1.0)
                    self.assertTrue(clean)
                    self.assertFalse(Path(f"/proc/{child_pid}").exists())
                    self.assertTrue(cp.cleanup_profile_dir(prof, clean=clean))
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
                os.write(tf.fileno(), b"X" * (1 << 20) + b"\nTAIL_SENTINEL_98765\n")
                pos_before = os.lseek(tf.fileno(), 0, os.SEEK_CUR)
                lengths: list[int] = []
                orig = os.pread
                with mock.patch("os.pread", side_effect=lambda fd, n, off: (lengths.append(n), orig(fd, n, off))[1]):
                    tail = cp._read_file_tail(tf, max_chars=2000, max_bytes=8192)
                self.assertEqual(pos_before, os.lseek(tf.fileno(), 0, os.SEEK_CUR))
                self.assertEqual(lengths, [8192])
                self.assertIn("TAIL_SENTINEL_98765", tail)

        def test_failed_post_spawn_setup_retains_profile_if_uncertain(self) -> None:
            with tempfile.TemporaryDirectory() as td:
                prof = Path(td) / "live-prof"
                prof.mkdir()
                (prof / "SingletonLock").write_text("active")
                fake_chrome = Path(td) / "fake-chrome"
                fake_chrome.write_text("#!/bin/sh\nsleep 30\n")
                fake_chrome.chmod(0o755)
                spawned: list[subprocess.Popen] = []
                orig_popen = subprocess.Popen
                with (
                    mock.patch("tempfile.mkdtemp", return_value=str(prof)),
                    mock.patch.object(cp, "_set_nonblocking", side_effect=OSError("nb boom")),
                    mock.patch.object(cp, "terminate_pinned_group", return_value=False) as mock_term,
                    mock.patch("subprocess.Popen", side_effect=lambda *a, **k: (spawned.append(p := orig_popen(*a, **k)), p)[1]),
                ):
                    with self.assertRaisesRegex(OSError, "nb boom"):
                        cp.run_probe(Path(td), browser_path=str(fake_chrome), control_path=Path(__file__))
                self.assertEqual(mock_term.call_count, 1)
                self.assertTrue((prof / "SingletonLock").is_file())
                for p in spawned:
                    try:
                        os.killpg(p.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    p.wait(timeout=1.0)

        def test_raf_focus_and_click_verifiers(self) -> None:
            with self.assertRaisesRegex(cp.ProbeError, "animation frame"):
                cp.verify_raf_result({"ok": False, "frames": 0, "reason": "fewer than two"})
            with self.assertRaisesRegex(cp.ProbeError, "wrong focus"):
                cp.verify_focus_matches(lambda: {"id": 9, "title": "Other"}, "kmscua-probe", time.monotonic() + 0.05)
            with self.assertRaisesRegex(cp.ProbeError, "trusted DOM click"):
                cp.verify_click_state({"clicks": 1, "trustedClicks": 0}, {"isTrusted": False})
            ok = cp.verify_click_state({"clicks": 1, "trustedClicks": 1}, {"isTrusted": True})
            self.assertTrue(ok["isTrusted"])

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(ChromeProbeUnitTests)
    return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Zero-port Chrome CDP-pipe + real private-desktop input smoke probe.")
    parser.add_argument("--session", type=Path, help="private-desktop session directory")
    parser.add_argument("--cua", default=None, help="path to cua binary (drives click via MCP)")
    parser.add_argument("--browser", default=None, help="path to Chrome/Chromium binary")
    parser.add_argument("--control", type=Path, default=None, help="path to private-desktop/control")
    parser.add_argument("--ozone", choices=("auto", "wayland", "x11"), default="auto")
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_S)
    parser.add_argument("--self-test", action="store_true", help="run offline unit tests and exit")
    args = parser.parse_args(argv)
    if args.self_test:
        return _run_self_test()
    if args.session is None:
        parser.error("--session DIR is required unless --self-test is passed")
    try:
        summary = run_probe(args.session, cua_path=args.cua, browser_path=args.browser, control_path=args.control, ozone_choice=args.ozone, timeout_s=args.timeout)
    except SystemExit as exc:
        if exc.code == SKIP_EXIT:
            print("chrome probe skipped: no google-chrome-stable, google-chrome, or chromium found in PATH", file=sys.stderr)
        raise
    except ProbeError as exc:
        print(f"chrome probe failed: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(summary))
    return 0


if __name__ == "__main__":
    sys.exit(main())
