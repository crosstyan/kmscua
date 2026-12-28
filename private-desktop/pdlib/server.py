import errno
import fcntl
import json
import os
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
from contextlib import ExitStack
from pathlib import Path

from pdlib.procs import DEFAULT_SYS, ManagedGroup, RegisteredRuns, SysEnv, _close_quiet, stop_managed_groups

SWAY_IPC_HEADER = struct.Struct("=6sII")
MAX_PREVIEW_BYTES = 80 << 20
VALID_SWAY_NODE_TYPES = frozenset({"root", "output", "workspace", "con", "floating_con", "dockarea"})


class AbortedBySignal(Exception):
    """Raised synchronously at poll/dispatch checkpoints when SignalLatch is set."""


class SafeStderr:
    """Wraps stderr so a broken diagnostic pipe after parent loss cannot abort cleanup."""

    def __init__(self, inner) -> None:
        self._inner = inner

    def write(self, data: str) -> int:
        try:
            return self._inner.write(data)
        except OSError:
            return len(data)

    def flush(self) -> None:
        try:
            self._inner.flush()
        except OSError:
            pass

    def __getattr__(self, name: str):
        return getattr(self._inner, name)


def diag(msg: str) -> None:
    try:
        print(msg, file=sys.stderr)
    except OSError:
        pass


def _make_nb_pipe() -> tuple[int, int]:
    r, w = os.pipe()
    for fd in (r, w):
        os.set_inheritable(fd, False)
        fcntl.fcntl(fd, fcntl.F_SETFL, fcntl.fcntl(fd, fcntl.F_GETFL) | os.O_NONBLOCK)
    return r, w


class FsCleanupTracker:
    def __init__(self) -> None:
        self.false_labels: list[str] = []
        self.io_errors: list[tuple[str, BaseException]] = []

    def track(self, label: str, fn) -> None:
        try:
            if fn() is False:
                self.false_labels.append(label)
        except BaseException as err:
            self.io_errors.append((label, err))


class CheckedExitStack(ExitStack):
    def __init__(self, *, strict: bool, tracker: FsCleanupTracker) -> None:
        super().__init__()
        self._strict, self._tracker = strict, tracker

    def __exit__(self, exc_type, exc_val, exc_tb):
        suppressed = super().__exit__(exc_type, exc_val, exc_tb)
        io_errs, false_lbls = self._tracker.io_errors, self._tracker.false_labels
        if not io_errs and not false_lbls:
            return suppressed
        if exc_type is None or suppressed:
            if io_errs:
                for lbl, err in io_errs[1:]:
                    diag(f"private desktop: secondary cleanup error ({lbl}): {err}")
                raise io_errs[0][1]
            if self._strict and false_lbls:
                raise RuntimeError(f"incomplete private desktop filesystem cleanup: {', '.join(false_lbls)}")
        else:
            for lbl, err in io_errs:
                diag(f"private desktop: cleanup error ({lbl}): {err}")
            if false_lbls:
                diag(f"private desktop: cleanup incomplete: {', '.join(false_lbls)}")
        return suppressed


class SignalLatch:
    """Latches first termination signal or lifetime-pipe EOF and wakes select() via self-pipe."""

    def __init__(self) -> None:
        self.first_signal: int | None = None
        self.signal_count: int = 0
        self.eof_seen: bool = False
        self._wake_r, self._wake_w = _make_nb_pipe()
        self._prev: dict[int, object] = {}

    @property
    def wake_fd(self) -> int:
        return self._wake_r

    def stopping(self) -> bool:
        return self.first_signal is not None or self.eof_seen

    def stop_exit_code(self) -> int:
        return (128 + self.first_signal) if self.first_signal is not None else 0

    def drain_wake(self) -> None:
        if self._wake_r >= 0:
            try:
                while os.read(self._wake_r, 64):
                    pass
            except OSError:
                pass

    def _wake(self, byte: bytes) -> None:
        if self._wake_w >= 0:
            try:
                os.write(self._wake_w, byte)
            except OSError:
                pass

    def record_eof(self) -> None:
        self.eof_seen = True
        self._wake(b"\x02")

    def record(self, signum: int, _frame: object = None) -> None:
        if self.first_signal is None:
            self.first_signal = int(signum)
        self.signal_count += 1
        self._wake(b"\x01")

    def install(self) -> "SignalLatch":
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            self._prev[sig] = signal.signal(sig, self.record)
        return self

    def close(self) -> None:
        for sig, prev in self._prev.items():
            try:
                signal.signal(sig, prev)
            except (OSError, ValueError):
                pass
        self._prev.clear()
        for attr in ("_wake_r", "_wake_w"):
            _close_quiet(getattr(self, attr, -1))
            setattr(self, attr, -1)


class EofMonitor:
    """Watches a lifetime pipe/socket read end and wakes SignalLatch on EOF/HUP/error/bytes."""

    def __init__(self, watch_fd: int, latch: SignalLatch, *, close_watch_fd: bool = True) -> None:
        self._watch_fd, self._close_watch_fd, self._latch = watch_fd, close_watch_fd, latch
        os.set_inheritable(watch_fd, False)
        fcntl.fcntl(watch_fd, fcntl.F_SETFL, fcntl.fcntl(watch_fd, fcntl.F_GETFL) | os.O_NONBLOCK)
        self._stop_r, self._stop_w = _make_nb_pipe()
        self._closed = False
        self._thread = threading.Thread(target=self._run, name="kmscua-eof", daemon=True)
        self._thread.start()

    def _run(self) -> None:
        poller = select.poll()
        hup = select.POLLHUP | select.POLLERR | select.POLLNVAL | getattr(select, "POLLRDHUP", 0)
        poller.register(self._stop_r, select.POLLIN)
        poller.register(self._watch_fd, select.POLLIN | select.POLLPRI | hup)
        while True:
            try:
                events = poller.poll()
            except InterruptedError:
                continue
            except OSError:
                self._latch.record_eof()
                return
            if any(fd == self._stop_r for fd, _ in events):
                return
            for fd, rev in events:
                if fd != self._watch_fd:
                    continue
                try:
                    os.read(self._watch_fd, 64)
                except BlockingIOError:
                    if rev & hup:
                        self._latch.record_eof()
                        return
                    continue
                except OSError:
                    pass
                self._latch.record_eof()
                return

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        if self._stop_w >= 0:
            try:
                os.write(self._stop_w, b"\x01")
            except OSError:
                pass
        self._thread.join(timeout=2.0)
        for attr in ("_stop_r", "_stop_w"):
            _close_quiet(getattr(self, attr, -1))
            setattr(self, attr, -1)
        if self._close_watch_fd and self._watch_fd >= 0:
            fd, self._watch_fd = self._watch_fd, -1
            _close_quiet(fd)


def _check_stop(stop_check, cancel_exc, msg: str) -> None:
    if stop_check is not None and stop_check():
        raise cancel_exc() if cancel_exc is not None else RuntimeError(msg)


def _wait_sock(sock: socket.socket, *, write: bool, deadline: float, stop_fd: int = -1, stop_check=None, cancel_exc=None, label: str = "socket") -> None:
    while True:
        _check_stop(stop_check, cancel_exc, f"{label} cancelled: private desktop stopping")
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError(f"{label} {'write' if write else 'read'} timed out")
        rlist = ([stop_fd] if stop_fd >= 0 else []) + ([] if write else [sock])
        wlist = [sock] if write else []
        readable, writable, _ = select.select(rlist, wlist, [], min(0.05, left) if write else left)
        _check_stop(stop_check, cancel_exc, f"{label} cancelled: private desktop stopping")
        if sock in (writable if write else readable):
            return
        if not write and not readable:
            raise TimeoutError(f"{label} read timed out")


def connect_unix_interruptible(
    path_str: str, *, deadline: float, stop_fd: int = -1, stop_check=None,
    cancel_msg: str = "socket connect cancelled: private desktop stopping",
    timeout_msg: str = "Unix socket connect timed out",
) -> socket.socket:
    while True:
        _check_stop(stop_check, None, cancel_msg)
        if deadline - time.monotonic() <= 0:
            raise TimeoutError(timeout_msg)
        sock = socket.socket(socket.AF_UNIX)
        try:
            sock.setblocking(False)
            try:
                sock.connect(path_str)
                return sock
            except InterruptedError:
                sock.close()
                continue
            except OSError as err:
                if err.errno == errno.EINPROGRESS:
                    _wait_sock(sock, write=True, deadline=deadline, stop_fd=stop_fd, stop_check=stop_check, label="Unix socket connect")
                    so_err = sock.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR)
                    if so_err != 0:
                        raise OSError(so_err, os.strerror(so_err)) from None
                    return sock
                if err.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                    sock.close()
                    rem = deadline - time.monotonic()
                    if rem <= 0:
                        raise TimeoutError(timeout_msg) from None
                    if stop_fd >= 0:
                        if select.select([stop_fd], [], [], min(0.02, rem))[0]:
                            _check_stop(stop_check, None, cancel_msg)
                    else:
                        time.sleep(min(0.02, rem))
                    continue
                raise
        except BaseException:
            sock.close()
            raise


def sendall_bounded(sock: socket.socket, payload: bytes, *, deadline: float, stop_fd: int = -1, stop_check=None, cancel_exc=None, label: str = "private desktop") -> None:
    sock.setblocking(False)
    view, sent = memoryview(payload), 0
    while sent < len(view):
        _wait_sock(sock, write=True, deadline=deadline, stop_fd=stop_fd, stop_check=stop_check, cancel_exc=cancel_exc, label=label)
        try:
            n = sock.send(view[sent:])
        except BlockingIOError:
            continue
        if n <= 0:
            raise RuntimeError(f"{label} socket closed during write")
        sent += n


def recv_exact_bounded(sock: socket.socket, size: int, *, deadline: float, stop_fd: int = -1, stop_check=None, label: str = "Sway IPC") -> bytes:
    buf = bytearray()
    while len(buf) < size:
        _wait_sock(sock, write=False, deadline=deadline, stop_fd=stop_fd, stop_check=stop_check, label=label)
        try:
            chunk = sock.recv(min(65536, size - len(buf)))
        except BlockingIOError:
            continue
        if not chunk:
            raise RuntimeError(f"{label} closed before full reply")
        buf.extend(chunk)
    return bytes(buf)


def recv_until_eof_or_limit(
    sock: socket.socket, limit: int | None, *, deadline: float, stop_fd: int = -1, stop_check=None,
    cancel_exc=None, stop_on_register_line: bool = False,
) -> bytes:
    sock.setblocking(False)
    buf = bytearray()
    while limit is None or len(buf) <= limit:
        _wait_sock(sock, write=False, deadline=deadline, stop_fd=stop_fd, stop_check=stop_check, cancel_exc=cancel_exc, label="private desktop")
        want = 65536 if limit is None else min(65536, limit + 1 - len(buf))
        try:
            part = sock.recv(want)
        except BlockingIOError:
            continue
        if not part:
            return bytes(buf)
        buf.extend(part)
        if stop_on_register_line and buf.startswith(b'["register-run"') and buf.endswith(b"\n") and buf.count(b"\n") == 1:
            return bytes(buf)
    raise ValueError("private desktop message exceeded size limit")


def readline_bounded(sock: socket.socket, limit: int, *, deadline: float) -> bytes:
    sock.setblocking(False)
    buf = bytearray()
    while len(buf) < limit:
        _wait_sock(sock, write=False, deadline=deadline, label="private desktop handshake")
        try:
            ch = sock.recv(1)
        except BlockingIOError:
            continue
        if not ch:
            break
        buf.extend(ch)
        if ch == b"\n":
            break
    return bytes(buf)


def query_sway(swaysock: str, kind: str, *, deadline: float | None = None, timeout: float = 2.0, stop_fd: int = -1, stop_check=None):
    opcode = {"get_outputs": 3, "get_tree": 4}[kind]
    eff_dl = (time.monotonic() + timeout) if deadline is None else deadline
    _check_stop(stop_check, None, "Sway IPC cancelled: private desktop stopping")
    ipc = connect_unix_interruptible(swaysock, deadline=eff_dl, stop_fd=stop_fd, stop_check=stop_check, cancel_msg="Sway IPC cancelled: private desktop stopping", timeout_msg="Sway IPC connect timed out")
    with ipc:
        sendall_bounded(ipc, SWAY_IPC_HEADER.pack(b"i3-ipc", 0, opcode), deadline=eff_dl, stop_fd=stop_fd, stop_check=stop_check, label="Sway IPC")
        magic, size, reply = SWAY_IPC_HEADER.unpack(recv_exact_bounded(ipc, SWAY_IPC_HEADER.size, deadline=eff_dl, stop_fd=stop_fd, stop_check=stop_check))
        if magic != b"i3-ipc" or reply != opcode or size > (8 << 20):
            raise RuntimeError("invalid Sway reply")
        return json.loads(recv_exact_bounded(ipc, size, deadline=eff_dl, stop_fd=stop_fd, stop_check=stop_check))


def check_geometry(swaysock: str, width: int, height: int, *, deadline: float | None = None, stop_fd: int = -1, stop_check=None) -> None:
    outputs = query_sway(swaysock, "get_outputs", deadline=deadline, stop_fd=stop_fd, stop_check=stop_check)
    if (
        not isinstance(outputs, list) or len(outputs) != 1 or not isinstance(outputs[0], dict)
        or outputs[0].get("name") != "HEADLESS-1" or not outputs[0].get("active", True)
        or outputs[0].get("rect") != {"x": 0, "y": 0, "width": width, "height": height}
        or outputs[0].get("scale") != 1 or outputs[0].get("transform") != "normal"
    ):
        raise RuntimeError("unexpected private output geometry")


def count_sway_windows(tree: object) -> int:
    if not isinstance(tree, dict) or tree.get("type") != "root" or not isinstance(tree.get("nodes"), list):
        raise RuntimeError("invalid Sway tree root")
    stack: list[object] = [tree]
    seen_ids: set[int] = set()
    count = 0
    while stack:
        node = stack.pop()
        if not isinstance(node, dict):
            raise RuntimeError("invalid Sway tree node")
        ntype = node.get("type")
        if not isinstance(ntype, str) or ntype not in VALID_SWAY_NODE_TYPES:
            raise RuntimeError(f"invalid Sway node type: {ntype!r}")
        nodes, floating = node.get("nodes", []), node.get("floating_nodes", [])
        if not isinstance(nodes, list) or not isinstance(floating, list):
            raise RuntimeError("invalid Sway tree children")
        nid, pid, app_id, shell, wid = node.get("id"), node.get("pid"), node.get("app_id"), node.get("shell"), node.get("window")
        if (
            (nid is not None and type(nid) is not int)
            or (pid is not None and (type(pid) is not int or pid <= 0))
            or (app_id is not None and not isinstance(app_id, str))
            or (shell is not None and (not isinstance(shell, str) or not shell))
            or (wid is not None and (type(wid) is not int or wid <= 0))
        ):
            raise RuntimeError("invalid Sway node field")
        has_client = (pid is not None) or bool(app_id) or (shell is not None) or (wid is not None)
        if ntype in ("con", "floating_con"):
            if has_client:
                if nid is None or nid not in seen_ids:
                    if nid is not None:
                        seen_ids.add(nid)
                    count += 1
                continue
        elif has_client:
            raise RuntimeError(f"unexpected client indicator on Sway {ntype} node")
        stack.extend(nodes)
        stack.extend(floating)
    return count


def focused(node: dict):
    if node.get("focused") and "pid" in node:
        return {"id": node["id"], "pid": node["pid"], "app_id": node.get("app_id"), "shell": node.get("shell"), "title": node["name"]}
    for child in node.get("nodes", []) + node.get("floating_nodes", []):
        if match := focused(child):
            return match
    return None


def chord(value: str, x11: bool = False):
    key, args = value.split("+"), []
    for mod in key[:-1]:
        mod = {"control": "ctrl", "super": "logo", "meta": "logo"}.get(mod.lower(), mod.lower())
        if mod not in ("shift", "ctrl", "logo", "alt", "altgr"):
            raise ValueError("invalid modifier")
        args.extend(("-M", mod))
    alias = {k.lower(): k for k in ("Return", "BackSpace", "Tab", "Escape", "Delete", "Home", "End", "Insert", "Left", "Right", "Up", "Down", "Page_Up", "Page_Down", "space", "Menu")}
    alias.update(enter="Return", esc="Escape", pageup="Page_Up", pagedown="Page_Down", super="Super_L")
    alias.update({"-": "minus", "=": "equal", "[": "bracketleft", "]": "bracketright", ";": "semicolon", "'": "apostrophe", ",": "comma", ".": "period", "/": "slash", "`": "grave", "\\": "backslash"})
    name = alias.get(key[-1].lower(), key[-1])
    if not re.fullmatch("[A-Za-z0-9_]+", name):
        raise ValueError("expected an XKB key name")
    if re.fullmatch("[fF][0-9]+", name):
        name = name.upper()
    if x11:
        xmap = {"logo": "Super_L", "altgr": "ISO_Level3_Shift"}
        return "+".join([*(xmap.get(m, m) for m in args[1::2]), name])
    return [*args, "-k", name]


def run_interruptible(cmd: list[str], *, env: dict[str, str], data: bytes | None = None, timeout: float = 5.0, latch: SignalLatch | None = None) -> bytes:
    if latch is not None and latch.stopping():
        raise AbortedBySignal()
    deadline = time.monotonic() + timeout
    proc = subprocess.Popen(cmd, env=env, stdin=subprocess.PIPE if data is not None else subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    group = ManagedGroup(proc)
    assert proc.stdout is not None and proc.stderr is not None
    out_fd, err_fd = proc.stdout.fileno(), proc.stderr.fileno()
    for fd in (out_fd, err_fd):
        fcntl.fcntl(fd, fcntl.F_SETFL, fcntl.fcntl(fd, fcntl.F_GETFL) | os.O_NONBLOCK)
    in_fd, in_view, in_off = -1, memoryview(data or b""), 0
    if proc.stdin is not None:
        if len(in_view) == 0:
            proc.stdin.close()
        else:
            in_fd = proc.stdin.fileno()
            fcntl.fcntl(in_fd, fcntl.F_SETFL, fcntl.fcntl(in_fd, fcntl.F_GETFL) | os.O_NONBLOCK)
    out_buf, err_buf, open_fds = bytearray(), bytearray(), {out_fd: True, err_fd: True}
    try:
        while open_fds[out_fd] or open_fds[err_fd] or in_fd >= 0:
            if latch is not None and latch.stopping():
                raise AbortedBySignal()
            left = deadline - time.monotonic()
            if left <= 0:
                raise subprocess.TimeoutExpired(cmd, timeout)
            rlist = [fd for fd, op in open_fds.items() if op] + ([latch.wake_fd] if (latch and latch.wake_fd >= 0) else [])
            readable, writable, _ = select.select(rlist, [in_fd] if in_fd >= 0 else [], [], min(0.1, left))
            if latch is not None and latch.wake_fd in readable:
                latch.drain_wake()
            if latch is not None and latch.stopping():
                raise AbortedBySignal()
            if in_fd >= 0 and in_fd in writable:
                try:
                    in_off += os.write(in_fd, in_view[in_off:])
                    if in_off >= len(in_view):
                        in_fd = -1
                        proc.stdin.close()
                except (BlockingIOError, BrokenPipeError) as err:
                    if isinstance(err, BrokenPipeError):
                        in_fd = -1
                        proc.stdin.close()
            for rfd, buf in ((out_fd, out_buf), (err_fd, err_buf)):
                if rfd in readable:
                    try:
                        chunk = os.read(rfd, 65536)
                    except BlockingIOError:
                        continue
                    if not chunk:
                        open_fds[rfd] = False
                    else:
                        buf.extend(chunk)
        while (rc := group.reap(timeout=0.05)) is None:
            if latch is not None and latch.stopping():
                raise AbortedBySignal()
            if time.monotonic() >= deadline:
                raise subprocess.TimeoutExpired(cmd, timeout)
        if rc != 0:
            raise subprocess.CalledProcessError(rc, cmd, output=bytes(out_buf), stderr=bytes(err_buf))
        return bytes(out_buf)
    except BaseException:
        if group.reaped_code is None and not group.lost_ownership:
            stop_managed_groups([group], grace_s=0.05, deadline=time.monotonic() + 0.5)
        raise
    finally:
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


def xwayland_display(env: dict[str, str], runtime: Path, *, latch: SignalLatch | None = None) -> str:
    path = runtime / "display"
    run_interruptible(["swaymsg", "-s", env["SWAYSOCK"], "-q", "exec", f"printenv DISPLAY > {path}"], env=env, timeout=5.0, latch=latch)
    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        if latch is not None and latch.stopping():
            raise AbortedBySignal()
        if path.is_file() and re.fullmatch(r":[0-9]+", display := path.read_text().strip()):
            return display
        wait_s = min(0.02, max(0.005, deadline - time.monotonic()))
        if latch is not None and latch.wake_fd >= 0:
            if select.select([latch.wake_fd], [], [], wait_s)[0]:
                latch.drain_wake()
        else:
            time.sleep(wait_s)
    if latch is not None and latch.stopping():
        raise AbortedBySignal()
    raise RuntimeError("private Sway did not provide an Xwayland display")


class PreviewServer:
    """Serves read-only PNG snapshots on `preview.sock` with exclusive worker-thread reaping."""

    def __init__(self, listener: socket.socket, env: dict[str, str]) -> None:
        self._listener, self._env = listener, env
        self._listener.setblocking(False)
        self._lock = threading.Lock()
        self._stopping = self._has_unreaped = False
        self._worker_clean = True
        self._stop_r, self._stop_w = _make_nb_pipe()
        self._active_client: socket.socket | None = None
        self._teardown_deadline: float | None = None
        self._thread = threading.Thread(target=self._run, name="kmscua-preview", daemon=True)

    def start(self) -> None:
        self._thread.start()

    def _pump(self, client: socket.socket) -> None:
        deadline = time.monotonic() + 5.0
        with self._lock:
            if self._stopping or self._has_unreaped:
                return
            proc = subprocess.Popen(["grim", "-c", "-l", "1", "-o", "HEADLESS-1", "-"], env=self._env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True)
            group = ManagedGroup(proc)
            self._active_client, self._has_unreaped = client, True
        eof = False
        try:
            assert proc.stdout is not None
            out_fd = proc.stdout.fileno()
            fcntl.fcntl(out_fd, fcntl.F_SETFL, fcntl.fcntl(out_fd, fcntl.F_GETFL) | os.O_NONBLOCK)
            client.setblocking(False)
            buf, total = bytearray(), 0
            while not self._stopping and not (eof and not buf):
                if (left := deadline - time.monotonic()) <= 0:
                    break
                rlist = [self._stop_r] + ([out_fd] if (not eof and len(buf) < 262144) else [])
                readable, writable, _ = select.select(rlist, [client] if buf else [], [], left)
                if self._stop_r in readable:
                    break
                if out_fd in readable:
                    try:
                        chunk = os.read(out_fd, 65536)
                    except BlockingIOError:
                        chunk = None
                    if chunk == b"":
                        eof = True
                    elif chunk:
                        total += len(chunk)
                        if total > MAX_PREVIEW_BYTES:
                            break
                        buf.extend(chunk)
                if client in writable and buf:
                    try:
                        del buf[: client.send(buf)]
                    except BlockingIOError:
                        pass
        except OSError:
            pass
        finally:
            for fn in (proc.stdout.close if proc.stdout else None, lambda: client.shutdown(socket.SHUT_RDWR)):
                if fn:
                    try:
                        fn()
                    except OSError:
                        pass
            reaped_ok = False
            try:
                until = self._teardown_deadline or (time.monotonic() + 1.0)
                if eof and not self._stopping:
                    reaped_ok = group.reap(timeout=max(0.1, min(1.0, until - time.monotonic()))) is not None and not group.lost_ownership
                if not reaped_ok and group.reaped_code is None and not group.lost_ownership:
                    reaped_ok = stop_managed_groups([group], grace_s=0.15, deadline=until)
                reaped_ok = reaped_ok and group.reaped_code is not None and not group.lost_ownership
            except BaseException as err:
                diag(f"private desktop: preview helper cleanup failed: {err}")
            with self._lock:
                self._active_client = None
                self._has_unreaped = not reaped_ok
                if not reaped_ok:
                    self._worker_clean = False

    def _run(self) -> None:
        while not self._stopping:
            with self._lock:
                if self._has_unreaped:
                    return
            try:
                readable, _, _ = select.select([self._listener, self._stop_r], [], [], 0.5)
            except (OSError, ValueError):
                return
            if self._stop_r in readable or self._stopping:
                return
            if self._listener not in readable:
                continue
            try:
                client, _ = self._listener.accept()
            except BlockingIOError:
                continue
            except OSError:
                return
            with client:
                self._pump(client)

    def stop(self, deadline: float) -> bool:
        with self._lock:
            self._stopping, self._teardown_deadline = True, deadline
            active_client = self._active_client
        if self._stop_w >= 0:
            try:
                os.write(self._stop_w, b"\x01")
            except OSError:
                pass
        for fn in (self._listener.close, (lambda: active_client.shutdown(socket.SHUT_RDWR)) if active_client else None):
            if fn:
                try:
                    fn()
                except OSError:
                    pass
        self._thread.join(timeout=max(0.1, deadline - time.monotonic()))
        if self._thread.is_alive():
            return False
        for attr in ("_stop_r", "_stop_w"):
            _close_quiet(getattr(self, attr, -1))
            setattr(self, attr, -1)
        with self._lock:
            return self._worker_clean and not self._has_unreaped


def serve(
    server: socket.socket, env: dict[str, str], sway: ManagedGroup, bus: ManagedGroup, owner_fn,
    width: int, height: int, tablet, pointer, app_env_payload: bytes, latch: SignalLatch, *,
    app_id: str = "", lazy_session: bool = False, memory_capped: bool = False,
    registered_runs: RegisteredRuns | None = None, scope_unit: str | None = None, sys_env: SysEnv = DEFAULT_SYS,
) -> int:
    def check_live() -> None:
        if latch.stopping():
            raise AbortedBySignal()

    def run(*cmd, data=None):
        return run_interruptible([str(c) for c in cmd], env=env, data=data, timeout=5.0, latch=latch)

    def query(kind: str, *, deadline: float):
        return query_sway(env["SWAYSOCK"], kind, deadline=deadline, stop_fd=latch.wake_fd, stop_check=latch.stopping)

    def geometry(*, deadline: float):
        check_geometry(env["SWAYSOCK"], width, height, deadline=deadline, stop_fd=latch.wake_fd, stop_check=latch.stopping)

    def request(args, client: socket.socket) -> bytes:
        check_live()
        if not isinstance(args, list) or not all(isinstance(a, str) for a in args):
            raise ValueError("expected command arguments")
        if args == ["windows"]:
            dl = time.monotonic() + 0.12
            geometry(deadline=dl)
            return json.dumps({"count": count_sway_windows(query("get_tree", deadline=dl))}, separators=(",", ":")).encode() + b"\n"
        if args[:1] == ["register-run"]:
            if not lazy_session or registered_runs is None or len(args) != 2 or not app_id or args[1] != app_id:
                raise ValueError("invalid private desktop command or arguments")
            registered_runs.register(
                client, scope_unit=scope_unit, check_live=check_live, sys_env=sys_env,
                send_fn=lambda c, p, d: sendall_bounded(c, p, deadline=d, stop_fd=latch.wake_fd, stop_check=latch.stopping, cancel_exc=AbortedBySignal),
                recv_fn=lambda c, lim, d: recv_until_eof_or_limit(c, lim, deadline=d, stop_fd=latch.wake_fd, stop_check=latch.stopping, cancel_exc=AbortedBySignal),
            )
            return b"OK\n"
        dl = time.monotonic() + 2.0
        geometry(deadline=dl)
        if args[:1] == ["guard"]:
            if len(args) < 3 or args[2] not in {"click", "move", "drag", "scroll", "key", "type", "pen"}:
                raise ValueError("guard requires a window id and an input command")
            current = focused(query("get_tree", deadline=dl))
            if not current or str(current["id"]) != args[1]:
                raise ValueError("focus changed; input refused")
            args = args[2:]
        check_live()
        match args:
            case ["info"]:
                info: dict[str, object] = {"backend": "sway", "width": width, "height": height}
                if tablet:
                    info["tablet"] = True
                if lazy_session:
                    info["register_run"] = True
                    info["memory_capped"] = bool(memory_capped)
                return json.dumps(info).encode() + b"\n"
            case ["app-env"]:
                return app_env_payload
            case ["focus"]:
                return json.dumps(focused(query("get_tree", deadline=dl)) or {}).encode() + b"\n"
            case ["screencopy"]:
                return os.fsencode(env["WAYLAND_DISPLAY"])
            case ["frame"]:
                return run("grim", "-l", "1", "-o", "HEADLESS-1", "-")
            case ["click", x, y, *rest] if len(rest) <= 2:
                pointer.click(int(x), int(y), *rest)
            case ["move", x, y]:
                pointer.move(int(x), int(y))
            case ["drag", x, y, a, b, *rest] if len(rest) <= 1:
                pointer.drag(int(x), int(y), int(a), int(b), *rest)
            case ["scroll", x, y, dx, dy]:
                pointer.scroll(int(x), int(y), int(dx), int(dy))
            case ["pen", body]:
                if not tablet:
                    raise ValueError("private desktop requires --tablet for stylus input")
                tablet.stroke(body, client, stop_fd=latch.wake_fd, stop_check=latch.stopping)
            case ["key", key]:
                is_x11 = "DISPLAY" in env and (focused(query("get_tree", deadline=dl)) or {}).get("shell") == "xwayland"
                check_live()
                run("xdotool", "key", chord(key, x11=True)) if is_x11 else run("wtype", "-s", "40", *chord(key))
            case ["type", text] if len(text) <= 65536 and "\0" not in text:
                is_x11 = "DISPLAY" in env and (focused(query("get_tree", deadline=dl)) or {}).get("shell") == "xwayland"
                check_live()
                run("xdotool", "type", "--delay", "1", "--file", "-", data=text.encode()) if is_x11 else run("wtype", "-s", "40", "-", data=text.encode())
            case _:
                raise ValueError("invalid private desktop command or arguments")
        return b"OK\n"

    def _close_srv() -> None:
        try:
            server.close()
        except OSError:
            pass

    server.setblocking(False)
    while True:
        if latch.stopping():
            _close_srv()
            return latch.stop_exit_code()
        if (app := owner_fn()) is not None and (owner_rc := app.exited_status()) is not None:
            return owner_rc
        if sway.exited_status() is not None or bus.exited_status() is not None:
            raise RuntimeError("private compositor or session bus exited")
        readable, _, _ = select.select([server, latch.wake_fd], [], [], 0.05)
        if latch.wake_fd in readable:
            latch.drain_wake()
        if latch.stopping():
            _close_srv()
            return latch.stop_exit_code()
        if server not in readable:
            continue
        try:
            client, _ = server.accept()
        except BlockingIOError:
            continue
        except OSError:
            if latch.stopping():
                return latch.stop_exit_code()
            raise
        with client:
            try:
                body = recv_until_eof_or_limit(client, 512 * 1024, deadline=time.monotonic() + 3.0, stop_fd=latch.wake_fd, stop_check=latch.stopping, cancel_exc=AbortedBySignal, stop_on_register_line=True)
                result = b"+" + request(json.loads(body), client)
            except AbortedBySignal:
                _close_srv()
                return latch.stop_exit_code()
            except (ValueError, subprocess.SubprocessError, OSError, RuntimeError, struct.error) as err:
                if latch.stopping():
                    _close_srv()
                    return latch.stop_exit_code()
                result = b"-" + str(err).encode()
            try:
                sendall_bounded(client, result, deadline=time.monotonic() + 3.0, stop_fd=latch.wake_fd, stop_check=latch.stopping, cancel_exc=AbortedBySignal)
            except AbortedBySignal:
                _close_srv()
                return latch.stop_exit_code()
            except (OSError, RuntimeError, TimeoutError):
                pass
