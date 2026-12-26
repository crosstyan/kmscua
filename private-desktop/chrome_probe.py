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


def _set_nonblocking(fd: int) -> None:
    flags = fcntl.fcntl(fd, fcntl.F_GETFL)
    fcntl.fcntl(fd, fcntl.F_SETFL, flags | os.O_NONBLOCK)


def kill_group(proc: subprocess.Popen[Any]) -> None:
    """Terminate and reap only the owned child process group."""
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
        try:
            proc.wait(timeout=1.0)
        except subprocess.TimeoutExpired:
            pass
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait(timeout=2.0)
    except ProcessLookupError:
        try:
            proc.wait(timeout=1.0)
        except subprocess.TimeoutExpired:
            pass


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
        "--password-store=basic",
        "--force-device-scale-factor=1",
        "--disable-features=WebAssemblyTrapHandler",
        "about:blank",
    ]
    for flag in argv[1:]:
        if flag == "--remote-debugging-port" or flag.startswith("--remote-debugging-port="):
            raise ProbeError(f"forbidden TCP debug flag in argv: {flag}")
        if flag == "--no-sandbox":
            raise ProbeError("forbidden --no-sandbox flag in argv")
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
        _set_nonblocking(r_fd)
        _set_nonblocking(w_fd)
        self.proc = proc
        self._log_file = log_file
        self.deadline = deadline if deadline is not None else (time.monotonic() + DEFAULT_TIMEOUT_S)
        self.max_frame_bytes = max_frame_bytes
        self._pending = bytearray()
        self._seq = 0
        self.session_id: str | None = None

    @classmethod
    def launch(
        cls,
        argv: list[str],
        env: dict[str, str],
        *,
        deadline: float | None = None,
    ) -> "CdpPipe":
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
        assert proc.stdin is not None and proc.stdout is not None
        return cls(
            proc.stdout.fileno(),
            proc.stdin.fileno(),
            proc=proc,
            log_file=log_file,
            deadline=deadline,
        )

    def stderr_tail(self, limit: int = 2000) -> str:
        if self._log_file is None:
            return ""
        try:
            self._log_file.seek(0)
            data = self._log_file.read()
        except OSError:
            return ""
        text = data.decode(errors="replace").strip()
        return text[-limit:] if len(text) > limit else text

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
                if self.proc is not None and self.proc.poll() is None:
                    try:
                        self.proc.wait(timeout=0.5)
                    except subprocess.TimeoutExpired:
                        pass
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
                if self.proc is not None and self.proc.poll() is None:
                    try:
                        self.proc.wait(timeout=0.5)
                    except subprocess.TimeoutExpired:
                        pass
                rc = self.proc.poll() if self.proc is not None else None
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

    def close(self) -> None:
        try:
            if self.proc is not None and self.proc.poll() is None and self._w_fd is not None:
                try:
                    self.call("Browser.close", browser_level=True, timeout=BROWSER_CLOSE_TIMEOUT_S)
                except ProbeError:
                    pass
            self._close_pipes()
            if self.proc is not None:
                if self.proc.poll() is None:
                    try:
                        self.proc.wait(timeout=BROWSER_CLOSE_TIMEOUT_S)
                    except subprocess.TimeoutExpired:
                        pass
                kill_group(self.proc)
        finally:
            self._close_pipes()
            if self._log_file is not None:
                try:
                    self._log_file.close()
                except OSError:
                    pass
                self._log_file = None


class CuaMcpClient:
    """Minimal stdio JSON-RPC client for `cua --private DIR mcp`."""

    def __init__(self, cua_path: str, session_dir: Path, deadline: float):
        self.deadline = deadline
        self.proc = subprocess.Popen(
            [cua_path, "--private", str(session_dir), "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self._ids = count(1)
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

    def _rpc(self, method: str, params: dict[str, Any], ident: int | None = None) -> Any:
        assert self.proc.stdin is not None and self.proc.stdout is not None
        req: dict[str, Any] = {"jsonrpc": "2.0", "method": method, "params": params}
        if ident is not None:
            req["id"] = ident
        try:
            self.proc.stdin.write(json.dumps(req) + "\n")
            self.proc.stdin.flush()
        except OSError as exc:
            raise ProbeError(f"cua mcp write failed on {method}: {exc}") from exc
        if ident is None:
            return None
        left = self.deadline - time.monotonic()
        if left <= 0 or not select.select([self.proc.stdout], [], [], left)[0]:
            raise ProbeError(f"cua mcp timed out waiting for {method}")
        line = self.proc.stdout.readline()
        if not line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise ProbeError(f"cua mcp exited on {method}: {err.strip()}")
        resp = json.loads(line)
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
            if self.proc.stdin:
                try:
                    self.proc.stdin.close()
                except OSError:
                    pass
            if self.proc.poll() is None:
                try:
                    self.proc.wait(timeout=4.0)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait(timeout=2.0)
        finally:
            for s in (self.proc.stdout, self.proc.stderr):
                if s is not None:
                    try:
                        s.close()
                    except OSError:
                        pass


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
    try:
        argv = build_chrome_argv(browser, profile_dir, ozone)
        cdp = CdpPipe.launch(argv, dict(os.environ), deadline=deadline)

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

        raf = cdp.evaluate(_setup_probe_page_js(probe_title), await_promise=True)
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

        # Read DOM click state via CDP within 2s (single click, never retried).
        verify_deadline = min(deadline, time.monotonic() + CLICK_VERIFY_TIMEOUT_S)
        last_state: tuple[Any, Any] = (None, None)
        clicked: dict[str, Any] | None = None
        while True:
            state = cdp.evaluate("({ probe: window.__probe, clicked: window.__clicked })")
            probe_val = state.get("probe") if isinstance(state, dict) else None
            clicked_val = state.get("clicked") if isinstance(state, dict) else None
            last_state = (probe_val, clicked_val)
            if isinstance(probe_val, dict) and probe_val.get("clicks", 0) > 0:
                clicked = verify_click_state(probe_val, clicked_val)
                break
            if time.monotonic() >= verify_deadline:
                verify_click_state(*last_state)
            time.sleep(0.05)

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
        if mcp is not None:
            mcp.close()
        if cdp is not None:
            cdp.close()
        shutil.rmtree(profile_dir, ignore_errors=True)


class ChromeProbeUnitTests(unittest.TestCase):
    def test_argv_excludes_remote_debugging_port_and_no_sandbox(self) -> None:
        for ozone in ("wayland", "x11"):
            argv = build_chrome_argv("/usr/bin/google-chrome-stable", "/tmp/probe-prof", ozone)
            self.assertIn("--remote-debugging-pipe", argv)
            self.assertIn("--user-data-dir=/tmp/probe-prof", argv)
            self.assertIn(f"--ozone-platform={ozone}", argv)
            self.assertIn("--disable-features=WebAssemblyTrapHandler", argv)
            for arg in argv:
                self.assertFalse(arg.startswith("--remote-debugging-port"), arg)
                self.assertNotEqual(arg, "--no-sandbox")
        with self.assertRaises(ProbeError):
            build_chrome_argv("/usr/bin/chrome", "relative/profile", "wayland")

    def test_browser_discovery_missing_and_invalid_env(self) -> None:
        self.assertIsNone(find_browser(env={"PATH": "/nonexistent-kmscua-bin"}))
        with self.assertRaises(ProbeError):
            find_browser(env={"KMSCUA_TEST_CHROME": "relative-chrome"})
        with self.assertRaises(ProbeError):
            find_browser(explicit="/nonexistent-kmscua-chrome")

    def test_split_coalesced_replies_and_events_and_session_match(self) -> None:
        c2s_r, c2s_w = os.pipe()
        s2c_r, s2c_w = os.pipe()
        cdp = CdpPipe(s2c_r, c2s_w, deadline=time.monotonic() + 5.0)
        try:
            cdp.session_id = "sess-A"
            # Deliver split mid-frame across two writes, plus coalesced frames for id=1 & id=2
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
        # Fill pipe buffer so next write would block forever without select deadline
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
