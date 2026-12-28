import array
import errno
import fcntl
import json
import os
import secrets
import select
import shutil
import signal
import socket
import stat
import subprocess
import sys
import time
from pathlib import Path

from pdlib.env import new_app_id, raise_oom_score_adj
from pdlib.paths import (
    OwnedDir,
    PEERCRED_STRUCT,
    PinnedSocket,
    allocate_lazy_session_dir,
    allocate_runtime_and_home,
    bind_pinned_socket,
    normalize_no_resolve,
    open_pinned_socket,
    open_session_dir,
    validate_ancestors,
)
from pdlib.procs import DEFAULT_SYS, SysEnv, _close_quiet, ensure_default_sigchld, parse_stat, read_bounded, read_unified_cgroup
from pdlib.server import AbortedBySignal, CheckedExitStack, FsCleanupTracker, SignalLatch, diag, run_interruptible

SCOPE_BOOT_ENV = "_KMSCUA_SCOPE_BOOT"
MAX_READY_LINE_BYTES = 4096
SO_PASSCRED = getattr(socket, "SO_PASSCRED", 16)
SCM_CREDENTIALS = getattr(socket, "SCM_CREDENTIALS", 2)
SCM_RIGHTS = getattr(socket, "SCM_RIGHTS", 1)
MSG_CMSG_CLOEXEC = getattr(socket, "MSG_CMSG_CLOEXEC", 0)
MSG_CTRUNC = getattr(socket, "MSG_CTRUNC", 8)
MSG_TRUNC = getattr(socket, "MSG_TRUNC", 0x20)


def verify_scope_limits(unit: str, want_max: int | None, want_swap: int | None, *, pid: int | str = "self", sys_env: SysEnv = DEFAULT_SYS) -> tuple[str, int | None, int | None]:
    rel = read_unified_cgroup(pid, sys_env=sys_env)
    if Path(rel).name != unit:
        raise RuntimeError(f"process is not inside expected scope {unit} (got {rel})")
    cg_dir = sys_env.cgroup_root / rel.lstrip("/")
    if not cg_dir.is_dir():
        raise RuntimeError(f"scope cgroup directory missing: {cg_dir}")
    if want_max is None:
        if want_swap is not None:
            raise RuntimeError("scope memory.swap.max requires memory.max")
        try:
            raw = (cg_dir / "memory.max").read_text().strip()
        except FileNotFoundError:
            return rel, None, None
        except OSError as err:
            raise RuntimeError(f"cannot read uncapped scope memory.max: {err}") from err
        if raw != "max":
            raise RuntimeError(f"uncapped scope {unit} unexpectedly enforces memory.max={raw!r}")
        return rel, None, None
    try:
        raw_max = (cg_dir / "memory.max").read_text().strip()
    except OSError as err:
        raise RuntimeError(f"cannot read scope memory.max: {err}") from err
    if not raw_max.isdigit() or int(raw_max) > want_max:
        raise RuntimeError(f"scope memory.max not enforced (expected <={want_max}, got {raw_max!r})")
    eff_swap: int | None = None
    if want_swap is not None:
        try:
            raw_swap = (cg_dir / "memory.swap.max").read_text().strip()
        except OSError as err:
            raise RuntimeError(f"cannot read scope memory.swap.max: {err}") from err
        if not raw_swap.isdigit() or int(raw_swap) > want_swap:
            raise RuntimeError(f"scope memory.swap.max not enforced (expected <={want_swap}, got {raw_swap!r})")
        eff_swap = int(raw_swap)
    return rel, int(raw_max), eff_swap


def scope_is_empty(cg_dir: Path) -> bool:
    try:
        if not stat.S_ISDIR(os.lstat(cg_dir).st_mode):
            return False
    except FileNotFoundError:
        return True
    except OSError:
        return False
    ev = read_bounded(cg_dir / "cgroup.events", 16384)
    if ev is None:
        return not os.path.lexists(cg_dir)
    if next((p[1] for ln in ev.decode("utf-8", errors="replace").splitlines() if len(p := ln.split()) == 2 and p[0] == "populated"), None) != "0":
        return False
    procs = read_bounded(cg_dir / "cgroup.procs", 16384)
    return (not os.path.lexists(cg_dir)) if procs is None else (procs.strip() == b"")


def cleanup_verified_scope(verified_unit: str | None, verified_cg_dir: Path | None, *, systemctl: str, deadline: float | None = None) -> bool:
    if verified_cg_dir is None:
        return True
    eff_dl = (time.monotonic() + 3.5) if deadline is None else deadline
    if verified_cg_dir.is_dir():
        if (kill_knob := verified_cg_dir / "cgroup.kill").is_file():
            try:
                kill_knob.write_text("1\n")
            except OSError as err:
                diag(f"private desktop: cgroup.kill failed on {verified_cg_dir}: {err}")
        if verified_unit is not None:
            try:
                res = subprocess.run([systemctl, "--user", "--no-ask-password", "stop", verified_unit], capture_output=True, text=True, timeout=max(0.5, min(3.0, eff_dl - time.monotonic())), check=False)
                if res.returncode != 0 and verified_cg_dir.exists():
                    diag(f"private desktop: systemctl stop {verified_unit} returned {res.stderr.strip() or res.returncode}")
            except (OSError, subprocess.SubprocessError) as err:
                diag(f"private desktop: systemctl stop {verified_unit} failed: {err}")
    settle_until = min(eff_dl, time.monotonic() + 1.5)
    while not scope_is_empty(verified_cg_dir):
        if time.monotonic() >= settle_until:
            return scope_is_empty(verified_cg_dir)
        time.sleep(0.03)
    return True


def join_verified_scope(expected_scope: str, peer_pid: int, pin: PinnedSocket, *, memory_capped: bool | None = True, sys_env: SysEnv = DEFAULT_SYS) -> None:
    uid = sys_env.eff_uid()
    if peer_pid <= 0:
        raise RuntimeError("cannot verify scope peer PID")
    try:
        peer_st = os.stat(sys_env.proc_root / str(peer_pid))
    except OSError as err:
        raise RuntimeError(f"private desktop peer exited before scope join: {err}") from err
    if peer_st.st_uid != uid:
        raise RuntimeError("private desktop peer UID mismatch")
    peer_rel = read_unified_cgroup(peer_pid, sys_env=sys_env)
    if Path(peer_rel).name != expected_scope:
        raise RuntimeError(f"private desktop peer is not in expected scope {expected_scope}")
    cg_dir = sys_env.cgroup_root / peer_rel.lstrip("/")
    procs_file = cg_dir / "cgroup.procs"
    if not cg_dir.is_dir() or not procs_file.is_file():
        raise RuntimeError(f"delegated scope cgroup unavailable at {cg_dir}")
    mem_max = cg_dir / "memory.max"
    try:
        raw = mem_max.read_text().strip()
    except FileNotFoundError:
        raw = None
    if memory_capped is True:
        if raw is None or not raw.isdigit() or int(raw) <= 0:
            raise RuntimeError(f"expected numeric memory.max on capped scope {expected_scope}, got {raw!r}")
        eff_capped = True
    elif memory_capped is False:
        if raw not in (None, "max"):
            raise RuntimeError(f"expected memory.max='max' on uncapped scope {expected_scope}, got {raw!r}")
        eff_capped = False
    else:
        if raw in (None, "max"):
            eff_capped = False
        elif raw.isdigit() and int(raw) > 0:
            eff_capped = True
        else:
            raise RuntimeError(f"invalid peer scope memory.max on {expected_scope}: {raw!r}")

    pin.require_match()
    if read_unified_cgroup("self", sys_env=sys_env) != peer_rel:
        try:
            fd = os.open(procs_file, os.O_WRONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
            try:
                os.write(fd, f"{os.getpid()}\n".encode("ascii"))
            finally:
                os.close(fd)
        except OSError as err:
            raise RuntimeError(f"cannot join private desktop scope {expected_scope} ({err})") from err
        if read_unified_cgroup("self", sys_env=sys_env) != peer_rel:
            raise RuntimeError(f"scope migration into {expected_scope} was not applied")
    if eff_capped:
        raise_oom_score_adj(300)


def strip_memory_args(raw_argv: list[str]) -> list[str]:
    sep = raw_argv.index("--") if "--" in raw_argv else len(raw_argv)
    out, skip = [], False
    for item in raw_argv[:sep]:
        if skip:
            skip = False
        elif item in ("--memory-max", "--memory-swap-max"):
            skip = True
        elif not (item.startswith("--memory-max=") or item.startswith("--memory-swap-max=")):
            out.append(item)
    return out + raw_argv[sep:]


def build_ready_line(*, session_dir: OwnedDir, control_dev: int, control_ino: int, width: int, height: int, tablet: bool, xwayland: bool) -> bytes:
    line = json.dumps({"v": 1, "dir": str(session_dir.path), "dir_dev": session_dir.dev, "dir_ino": session_dir.ino, "control_dev": control_dev, "control_ino": control_ino, "width": width, "height": height, "tablet": bool(tablet), "xwayland": bool(xwayland)}, separators=(",", ":")).encode("utf-8") + b"\n"
    if len(line) > MAX_READY_LINE_BYTES:
        raise RuntimeError("lazy readiness record exceeds 4096-byte budget")
    return line


def validate_inner_ready_line(raw: bytes, *, session_dir: OwnedDir, control_pin: PinnedSocket, width: int, height: int, tablet: bool, xwayland: bool) -> bytes:
    if not raw or len(raw) > MAX_READY_LINE_BYTES or not raw.endswith(b"\n") or b"\n" in raw[:-1]:
        raise RuntimeError("invalid or oversized inner lazy readiness record")
    rec = json.loads(raw[:-1].decode("utf-8"))
    exp = {"v": 1, "dir": str(session_dir.path), "dir_dev": session_dir.dev, "dir_ino": session_dir.ino, "control_dev": control_pin.dev, "control_ino": control_pin.ino, "width": width, "height": height, "tablet": bool(tablet), "xwayland": bool(xwayland)}
    if not isinstance(rec, dict) or rec.keys() != exp.keys() or any(type(rec[k]) is not type(v) or rec[k] != v for k, v in exp.items()):
        raise RuntimeError("inner lazy readiness record mismatch")
    return raw


def write_ready_and_close(ready_fd: int, line: bytes) -> bool:
    try:
        view, sent = memoryview(line), 0
        while sent < len(view):
            try:
                n = os.write(ready_fd, view[sent:])
            except OSError as err:
                if err.errno == errno.EPIPE:
                    return False
                raise
            if n <= 0:
                return False
            sent += n
        return True
    finally:
        _close_quiet(ready_fd)


def probe_scoped_manager(*, sys_env: SysEnv, latch: SignalLatch) -> tuple[str, str, bool]:
    if not (sys_env.cgroup_root / "cgroup.controllers").is_file():
        raise RuntimeError("--memory-max requires unified cgroup v2 (/sys/fs/cgroup/cgroup.controllers)")
    systemd_run, systemctl = shutil.which("systemd-run"), shutil.which("systemctl")
    if not systemd_run or not systemctl:
        raise RuntimeError("--memory-max requires systemd-run and systemctl in PATH")
    try:
        run_interruptible([systemctl, "--user", "--no-ask-password", "show", "--property=Version"], env=dict(os.environ), timeout=3.0, latch=latch)
    except AbortedBySignal:
        raise
    except (OSError, subprocess.SubprocessError) as err:
        raise RuntimeError(f"user systemd manager unavailable for --memory-max: {err}") from err
    help_raw = run_interruptible([systemd_run, "--help"], env=dict(os.environ), timeout=2.0, latch=latch)
    return systemd_run, systemctl, b"--expand-environment" in help_raw


def can_use_auto_lazy_scope(argv: list[str], *, sys_env: SysEnv = DEFAULT_SYS, latch: SignalLatch) -> bool:
    if sys_env.proc_root != Path("/proc") or sys_env.cgroup_root != Path("/sys/fs/cgroup"):
        return False
    try:
        self_rel = read_unified_cgroup("self", sys_env=sys_env)
    except (OSError, RuntimeError):
        return False
    uid = sys_env.eff_uid()
    user_svc = f"user.slice/user-{uid}.slice/user@{uid}.service"
    if not self_rel.startswith(f"/{user_svc}/") or not os.access(sys_env.cgroup_root / user_svc / "cgroup.procs", os.W_OK):
        return False
    try:
        _, _, has_expand_no = probe_scoped_manager(sys_env=sys_env, latch=latch)
    except AbortedBySignal:
        raise
    except (OSError, RuntimeError, subprocess.SubprocessError):
        return False
    return has_expand_no or not any("$" in arg for arg in argv)


def send_seqpacket_interruptible(sock: socket.socket, payload: bytes, *, deadline: float, latch: SignalLatch, label: str) -> None:
    sock.setblocking(False)
    while True:
        if latch.stopping():
            raise AbortedBySignal()
        if (left := deadline - time.monotonic()) <= 0:
            raise TimeoutError(f"timed out sending {label} on scoped relay")
        rw, wr, _ = select.select([latch.wake_fd], [sock], [], min(0.05, left))
        if latch.wake_fd in rw:
            latch.drain_wake()
        if latch.stopping():
            raise AbortedBySignal()
        if sock not in wr:
            continue
        try:
            sent = sock.send(payload)
        except (BlockingIOError, InterruptedError):
            continue
        except OSError as err:
            if err.errno in (errno.EPIPE, errno.ECONNRESET):
                if not latch.stopping():
                    latch.record_eof()
                raise AbortedBySignal() from None
            raise
        if sent != len(payload):
            raise RuntimeError(f"short SEQPACKET send for {label}")
        return


def receive_relay_handles(relay_sock: socket.socket, *, token: str, unit: str, latch: SignalLatch):
    deadline = time.monotonic() + 5.0
    send_seqpacket_interruptible(relay_sock, json.dumps({"type": "hello", "token": token, "unit": unit}, separators=(",", ":")).encode("utf-8"), deadline=deadline, latch=latch, label="scoped relay hello")
    msg, ancdata, flags = b"", [], 0
    while True:
        if latch.stopping():
            raise AbortedBySignal()
        if (left := deadline - time.monotonic()) <= 0:
            raise RuntimeError("timed out waiting for outer scoped relay acknowledgement")
        readable, _, _ = select.select([relay_sock, latch.wake_fd], [], [], min(0.05, left))
        if latch.wake_fd in readable:
            latch.drain_wake()
        if latch.stopping():
            raise AbortedBySignal()
        if relay_sock not in readable:
            continue
        try:
            msg, ancdata, flags, _ = relay_sock.recvmsg(8192, socket.CMSG_SPACE(array.array("i", [0, 0]).itemsize * 4), MSG_CMSG_CLOEXEC)
        except (BlockingIOError, InterruptedError):
            continue
        except ConnectionResetError:
            msg, ancdata, flags = b"", [], 0
        break

    rec_fds: list[int] = []
    for cl, ct, cd in ancdata:
        if cl == socket.SOL_SOCKET and ct == SCM_RIGHTS:
            arr = array.array("i")
            arr.frombytes(cd[: len(cd) - (len(cd) % arr.itemsize)])
            rec_fds.extend(int(fd) for fd in arr if int(fd) >= 0)

    owned: list = []
    try:
        for fd in rec_fds:
            os.set_inheritable(fd, False)
        if not msg:
            if not latch.stopping():
                latch.record_eof()
            raise AbortedBySignal()
        if (flags & (MSG_CTRUNC | MSG_TRUNC)) or len(rec_fds) != 2:
            raise RuntimeError("invalid FD transfer in outer scoped relay acknowledgement")
        control_sock, preview_sock = socket.socket(fileno=rec_fds.pop(0)), socket.socket(fileno=rec_fds.pop(0))
        owned.extend((control_sock, preview_sock))
        ack = json.loads(msg.decode("utf-8"))
        if not isinstance(ack, dict) or ack.get("type") != "ack":
            raise RuntimeError("invalid outer scoped relay acknowledgement payload")
        session_dir = open_session_dir(Path(ack["dir"]), create=False, lock=False)
        runtime_dir = open_session_dir(Path(ack["runtime"]), create=False, lock=False, check_sockets=False)
        home_dir = open_session_dir(Path(ack["home"]), create=False, lock=False, check_sockets=False)
        owned.extend((session_dir, runtime_dir, home_dir))
        if [session_dir.dev, session_dir.ino] != ack.get("dir_id") or [runtime_dir.dev, runtime_dir.ino] != ack.get("runtime_id") or [home_dir.dev, home_dir.ino] != ack.get("home_id"):
            raise RuntimeError("borrowed directory identity mismatch")
        uid = os.getuid()
        control_pin, preview_pin = open_pinned_socket(session_dir, "control.sock"), open_pinned_socket(session_dir, "preview.sock")
        owned.extend((control_pin, preview_pin))
        for s_obj, p_obj, key in ((control_sock, control_pin, "control_id"), (preview_sock, preview_pin, "preview_id")):
            st = os.fstat(s_obj.fileno())
            if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid or s_obj.getsockname() != str(p_obj.path) or [p_obj.dev, p_obj.ino] != ack.get(key):
                raise RuntimeError(f"transferred socket identity mismatch ({key})")
        session_created = bool(ack.get("session_created", False))
        return session_dir, runtime_dir, home_dir, control_sock, control_pin, preview_sock, preview_pin, session_created
    except BaseException:
        for fd in rec_fds:
            _close_quiet(fd)
        for obj in reversed(owned):
            try:
                obj.close()
            except OSError:
                pass
        raise


def cleanup_borrowed_if_outer_dead(
    session_dir: OwnedDir,
    runtime_dir: OwnedDir,
    home_dir: OwnedDir,
    control_pin: PinnedSocket,
    preview_pin: PinnedSocket,
    *,
    session_created: bool,
) -> None:
    """If outer scope supervisor died abruptly (e.g. SIGKILL) and released its exclusive
    directory locks, take over those locks, revalidate identities, and clean up matching
    sockets/runtime/home (preserving caller-created session directories)."""
    try:
        try:
            fcntl.flock(session_dir.fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            # Outer supervisor is still alive and owns filesystem cleanup.
            return
        session_dir.locked = True
        if session_dir.matches_path():
            control_pin.unlink_if_same()
            preview_pin.unlink_if_same()
            if session_created:
                session_dir.created = True
                session_dir.remove_empty_if_created()
        for aux_dir in (runtime_dir, home_dir):
            if aux_dir.fd < 0:
                continue
            try:
                fcntl.flock(aux_dir.fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                continue
            aux_dir.locked = True
            if aux_dir.matches_path():
                aux_dir.remove_tree_if_same()
    finally:
        for obj in (preview_pin, control_pin, home_dir, runtime_dir, session_dir):
            try:
                obj.close()
            except OSError:
                pass


def connect_pinned_seqpacket_relay(relay_path: Path, expected_id: list[int] | tuple[int, int]) -> socket.socket:
    """Connect to outer's mode-0600 `SOCK_SEQPACKET` relay socket inside `runtime_dir`."""
    uid = os.getuid()
    rt_dir = open_session_dir(relay_path.parent, create=False, lock=False, check_sockets=False)
    rpin = None
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    try:
        rpin = open_pinned_socket(rt_dir, relay_path.name)
        if [rpin.dev, rpin.ino] != list(expected_id):
            raise RuntimeError("scoped relay socket identity mismatch")
        sock.settimeout(5.0)
        sock.connect(str(rpin.path))
        _, peer_uid, _ = PEERCRED_STRUCT.unpack(sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, PEERCRED_STRUCT.size))
        if peer_uid != uid:
            raise RuntimeError("scoped relay peer UID mismatch")
        rpin.require_match("scoped relay socket replaced")
        return sock
    except BaseException:
        sock.close()
        raise
    finally:
        if rpin is not None:
            rpin.close()
        rt_dir.close()


def _terminate_child_bounded(child: subprocess.Popen, *, grace_s: float, kill_wait_s: float) -> bool:
    for fn, wait_s in ((child.terminate, max(0.05, grace_s)), (child.kill, max(0.1, kill_wait_s))):
        if child.poll() is None:
            try:
                fn()
            except ProcessLookupError:
                pass
            try:
                child.wait(timeout=wait_s)
            except subprocess.TimeoutExpired:
                pass
    return child.poll() is not None


def supervise_scoped_launch(
    *, start_script: Path, forwarded_argv: list[str], raw_dir: Path | None, lazy_session: bool, forward_eof: bool,
    width: int, height: int, tablet: bool, xwayland: bool, max_norm: str | None, max_bytes: int | None,
    swap_norm: str | None, swap_bytes: int | None, ready_fd: int, latch: SignalLatch,
    sys_env: SysEnv = DEFAULT_SYS, shutdown_budget_s: float = 6.5,
) -> int:
    """Unified outer unscoped supervisor for both lazy and manual scoped launches."""
    ensure_default_sigchld()
    uid = sys_env.eff_uid()
    if not lazy_session:
        assert raw_dir is not None
        validate_ancestors(normalize_no_resolve(raw_dir), uid, allow_missing_leaf=True)

    def _close_ready() -> None:
        nonlocal ready_fd
        if ready_fd >= 0:
            fd, ready_fd = ready_fd, -1
            _close_quiet(fd)

    fs_tracker = FsCleanupTracker()
    try:
        if latch.stopping():
            return latch.stop_exit_code()
        try:
            systemd_run, systemctl, has_expand_no = probe_scoped_manager(sys_env=sys_env, latch=latch)
        except AbortedBySignal:
            return latch.stop_exit_code()
        if not has_expand_no and any("$" in arg for arg in forwarded_argv):
            raise RuntimeError("systemd-run lacks --expand-environment=no and argv contains '$'")
        if latch.stopping():
            return latch.stop_exit_code()

        with CheckedExitStack(strict=lazy_session, tracker=fs_tracker) as resources:
            session_dir = allocate_lazy_session_dir() if lazy_session else open_session_dir(raw_dir, create=True, lock=True)  # type: ignore[arg-type]
            resources.callback(fs_tracker.track, "session_dir", session_dir.remove_empty_if_created)
            control_sock, control_pin = bind_pinned_socket(session_dir, "control.sock")
            resources.callback(fs_tracker.track, "control.sock", control_pin.unlink_if_same)
            resources.callback(control_sock.close)
            preview_sock, preview_pin = bind_pinned_socket(session_dir, "preview.sock")
            resources.callback(fs_tracker.track, "preview.sock", preview_pin.unlink_if_same)
            resources.callback(preview_sock.close)
            runtime_dir, home_dir = allocate_runtime_and_home()
            resources.callback(fs_tracker.track, "runtime_dir", runtime_dir.remove_tree_if_same)
            resources.callback(fs_tracker.track, "home_dir", home_dir.remove_tree_if_same)
            if latch.stopping():
                return latch.stop_exit_code()

            app_id, token = new_app_id(), secrets.token_hex(8)
            unit = f"cua-{app_id}.scope"
            use_stdin = lazy_session or forward_eof
            outer_relay: socket.socket | None = None
            inner_relay: socket.socket | None = None
            relay_listener: socket.socket | None = None
            relay_pin: PinnedSocket | None = None
            outer_open = False

            def _close_outer() -> None:
                nonlocal outer_open, outer_relay
                outer_open = False
                if outer_relay is not None:
                    s, outer_relay = outer_relay, None
                    try:
                        s.close()
                    except OSError:
                        pass

            def _close_listener() -> None:
                nonlocal relay_listener
                if relay_listener is not None:
                    s, relay_listener = relay_listener, None
                    try:
                        s.close()
                    except OSError:
                        pass

            resources.callback(_close_outer)
            resources.callback(_close_listener)
            boot_meta: dict[str, object] = {
                "mode": "relay", "id": app_id, "unit": unit, "max_bytes": max_bytes, "swap_bytes": swap_bytes,
                "token": token, "arm_eof": True, "send_ready": lazy_session,
            }
            if use_stdin:
                outer_relay, inner_relay = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                os.set_inheritable(outer_relay.fileno(), False)
                outer_relay.setsockopt(socket.SOL_SOCKET, SO_PASSCRED, 1)
                outer_relay.setblocking(False)
                outer_open = True
                boot_meta["relay_fd"] = 0
            else:
                relay_listener, relay_pin = bind_pinned_socket(runtime_dir, f".relay-{token}.sock", sock_type=socket.SOCK_SEQPACKET)
                resources.callback(fs_tracker.track, "relay.sock", relay_pin.unlink_if_same)
                relay_listener.setsockopt(socket.SOL_SOCKET, SO_PASSCRED, 1)
                relay_listener.listen(1)
                relay_listener.setblocking(False)
                boot_meta["relay_path"] = str(relay_pin.path)
                boot_meta["relay_id"] = [relay_pin.dev, relay_pin.ino]

            boot_payload = json.dumps(boot_meta, separators=(",", ":"))
            cmd = [
                systemd_run, "--user", "--no-ask-password", "--quiet", "--scope", "--collect",
                f"--unit={unit}", "--description=kmscua private desktop",
                *(["--expand-environment=no"] if has_expand_no else []), "-p", "Delegate=yes",
                *(["-p", f"MemoryMax={max_norm}"] if max_norm is not None else []),
                *(["-p", f"MemorySwapMax={swap_norm}"] if swap_norm is not None else []),
                "--", sys.executable, "-I", "-B", str(start_script), *forwarded_argv,
            ]
            child_env = dict(os.environ, **{SCOPE_BOOT_ENV: boot_payload})
            try:
                if use_stdin:
                    assert inner_relay is not None
                    child = subprocess.Popen(cmd, env=child_env, stdin=inner_relay.fileno(), stdout=2 if lazy_session else None, stderr=2 if lazy_session else None, close_fds=True)
                else:
                    child = subprocess.Popen(cmd, env=child_env, close_fds=True)
            finally:
                if inner_relay is not None:
                    inner_relay.close()

            verified_unit: str | None = None
            verified_cg_dir: Path | None = None
            shutdown_dl: float | None = None
            forwarded_sigs = 0
            cleanup_ok = True

            def _sync_stop(budget_s: float) -> None:
                nonlocal shutdown_dl, forwarded_sigs
                if latch.stopping() and shutdown_dl is None:
                    shutdown_dl = time.monotonic() + budget_s
                    _close_listener()
                    _close_outer()
                if latch.signal_count > forwarded_sigs:
                    forwarded_sigs = latch.signal_count
                    if child.poll() is None:
                        try:
                            child.send_signal(latch.first_signal or signal.SIGTERM)
                        except ProcessLookupError:
                            pass

            def _child_rc(rc: int) -> int:
                if latch.first_signal is not None:
                    return 128 + latch.first_signal if (rc == 0 or lazy_session) else (rc if rc > 0 else 128 - rc)
                if latch.eof_seen and rc == 0:
                    return 0
                if lazy_session and rc == 0:
                    return 1
                return rc if rc >= 0 else 128 - rc

            def _wait_event(phase_dl: float | None, stop_budget: float, timeout_msg: str | None) -> tuple[str, int]:
                while True:
                    _sync_stop(stop_budget)
                    if (rc := child.poll()) is not None:
                        return "exit", rc
                    if shutdown_dl is not None:
                        if time.monotonic() >= shutdown_dl:
                            return "stop_timeout", latch.stop_exit_code()
                        if select.select([latch.wake_fd], [], [], max(0.005, min(0.05, shutdown_dl - time.monotonic())))[0]:
                            latch.drain_wake()
                        continue
                    now = time.monotonic()
                    if phase_dl is not None and now >= phase_dl:
                        raise RuntimeError(timeout_msg or "scoped phase timed out")
                    wait_s = 0.05 if phase_dl is None else min(0.05, max(0.005, phase_dl - now))
                    watch_sock = relay_listener if relay_listener is not None else (outer_relay if outer_open else None)
                    rlist = [latch.wake_fd] + ([watch_sock] if watch_sock is not None else [])
                    readable, _, _ = select.select(rlist, [], [], wait_s)
                    if latch.wake_fd in readable:
                        latch.drain_wake()
                    _sync_stop(stop_budget)
                    if shutdown_dl is None and watch_sock is not None and watch_sock in readable:
                        return ("accept" if watch_sock is relay_listener else "relay"), 0

            try:
                # Phase 1: Accept (if path relay), verify hello + SO_PASSCRED + cgroup limits, transfer sockets.
                ack_dl = time.monotonic() + 5.0
                while True:
                    ev, val = _wait_event(ack_dl, min(1.5, shutdown_budget_s), "timed out waiting for scoped relay handshake")
                    if ev == "stop_timeout":
                        return val
                    if ev == "exit":
                        if latch.stopping() or not lazy_session:
                            return _child_rc(val)
                        raise RuntimeError(f"scoped inner launcher exited ({val}) before relay verification")
                    if ev == "accept":
                        assert relay_listener is not None
                        try:
                            conn, _ = relay_listener.accept()
                        except BlockingIOError:
                            continue
                        os.set_inheritable(conn.fileno(), False)
                        conn.setsockopt(socket.SOL_SOCKET, SO_PASSCRED, 1)
                        conn.setblocking(False)
                        outer_relay, outer_open = conn, True
                        _close_listener()
                        continue
                    assert outer_relay is not None
                    try:
                        msg, ancdata, flags, _ = outer_relay.recvmsg(4096, socket.CMSG_SPACE(PEERCRED_STRUCT.size))
                    except BlockingIOError:
                        continue
                    if not msg:
                        if latch.stopping():
                            return latch.stop_exit_code()
                        raise RuntimeError("scoped relay closed before verification")
                    if flags & MSG_CTRUNC:
                        raise RuntimeError("truncated control message on scoped relay")
                    creds = next((PEERCRED_STRUCT.unpack(cd[: PEERCRED_STRUCT.size]) for cl, ct, cd in ancdata if cl == socket.SOL_SOCKET and ct == SCM_CREDENTIALS and len(cd) >= PEERCRED_STRUCT.size), None)
                    if creds is None or creds[1] != uid or creds[0] <= 0 or os.stat(sys_env.proc_root / str(creds[0])).st_uid != uid:
                        raise RuntimeError("scoped relay peer credential mismatch")
                    parsed_peer = parse_stat(read_bounded(sys_env.proc_root / str(creds[0]) / "stat", 16384) or b"")
                    if parsed_peer is None or parsed_peer[0] in (b"Z", b"X", b"x"):
                        raise RuntimeError("scoped relay peer is not a live process")
                    hello = json.loads(msg.decode("utf-8"))
                    if not isinstance(hello, dict) or hello.get("type") != "hello" or hello.get("token") != token or hello.get("unit") != unit:
                        raise RuntimeError("scoped relay handshake payload mismatch")
                    inner_rel, _, _ = verify_scope_limits(unit, max_bytes, swap_bytes, pid=creds[0], sys_env=sys_env)
                    if not (session_dir.matches_path() and control_pin.matches() and preview_pin.matches() and runtime_dir.matches_path() and home_dir.matches_path()):
                        raise RuntimeError("session paths changed before scoped relay transfer")
                    if relay_pin is not None:
                        relay_pin.unlink_if_same()
                    verified_unit, verified_cg_dir = unit, sys_env.cgroup_root / inner_rel.lstrip("/")
                    ack_body = json.dumps(
                        {"type": "ack", "dir": str(session_dir.path), "dir_id": [session_dir.dev, session_dir.ino],
                         "session_created": bool(session_dir.created),
                         "control_id": [control_pin.dev, control_pin.ino], "preview_id": [preview_pin.dev, preview_pin.ino],
                         "runtime": str(runtime_dir.path), "runtime_id": [runtime_dir.dev, runtime_dir.ino],
                         "home": str(home_dir.path), "home_id": [home_dir.dev, home_dir.ino]},
                        separators=(",", ":"),
                    ).encode("utf-8")
                    fds_arr = array.array("i", [control_sock.fileno(), preview_sock.fileno()])
                    ack_end = time.monotonic() + 2.0
                    while not latch.stopping() and shutdown_dl is None:
                        _sync_stop(min(1.5, shutdown_budget_s))
                        if latch.stopping() or shutdown_dl is not None:
                            break
                        if time.monotonic() >= ack_end:
                            raise TimeoutError("timed out sending scoped relay acknowledgement")
                        rw, wr, _ = select.select([latch.wake_fd], [outer_relay], [], min(0.05, max(0.005, ack_end - time.monotonic())))
                        if rw:
                            latch.drain_wake()
                        if outer_relay in wr:
                            outer_relay.sendmsg([ack_body], [(socket.SOL_SOCKET, SCM_RIGHTS, fds_arr)])
                            break
                    if latch.stopping() or shutdown_dl is not None:
                        continue
                    control_sock.close()
                    preview_sock.close()
                    break

                # Phase 2 (lazy only): Receive, validate, and forward single READY line.
                if lazy_session:
                    ready_dl = time.monotonic() + 25.0
                    while True:
                        ev, val = _wait_event(ready_dl, shutdown_budget_s, "timed out waiting for scoped inner desktop readiness")
                        if ev == "stop_timeout":
                            return val
                        if ev == "exit":
                            if latch.stopping():
                                return _child_rc(val)
                            raise RuntimeError(f"scoped inner launcher exited ({val}) before readiness")
                        try:
                            pkt = outer_relay.recv(MAX_READY_LINE_BYTES + 256)
                        except BlockingIOError:
                            continue
                        if not pkt:
                            if latch.stopping():
                                return latch.stop_exit_code()
                            raise RuntimeError("scoped relay closed before readiness")
                        validated = validate_inner_ready_line(pkt, session_dir=session_dir, control_pin=control_pin, width=width, height=height, tablet=tablet, xwayland=xwayland)
                        rfd, ready_fd = ready_fd, -1
                        if not write_ready_and_close(rfd, validated):
                            latch.record_eof()
                            _sync_stop(shutdown_budget_s)
                        break

                # Phase 3: Supervise running scoped child until exit, EOF, signal, or relay drop.
                while True:
                    ev, val = _wait_event(None, shutdown_budget_s, None)
                    if ev == "stop_timeout":
                        return val
                    if ev == "exit":
                        return _child_rc(val)
                    try:
                        extra = outer_relay.recv(256)
                    except BlockingIOError:
                        continue
                    except OSError:
                        extra = b""
                    if extra == b"":
                        _close_outer()
                        if lazy_session and not latch.stopping():
                            settle_end = time.monotonic() + 0.25
                            while child.poll() is None and time.monotonic() < settle_end and not latch.stopping():
                                _sync_stop(shutdown_budget_s)
                                if select.select([latch.wake_fd], [], [], 0.02)[0]:
                                    latch.drain_wake()
                            if child.poll() is None and not latch.stopping():
                                raise RuntimeError("scoped inner closed lifetime relay while still running")
                    elif extra:
                        _close_outer()
                        raise RuntimeError("unexpected post-ready message on scoped relay")
            finally:
                _close_ready()
                _close_listener()
                _close_outer()
                cleanup_dl = time.monotonic() + 4.5
                stage_err: BaseException | None = None
                try:
                    if child.poll() is None:
                        try:
                            child.wait(timeout=0.8 if shutdown_dl is not None else 1.5)
                        except subprocess.TimeoutExpired:
                            pass
                    if verified_cg_dir is not None and child.poll() is None and (kk := verified_cg_dir / "cgroup.kill").is_file():
                        try:
                            kk.write_text("1\n")
                        except OSError:
                            pass
                    if not _terminate_child_bounded(child, grace_s=0.2, kill_wait_s=1.5):
                        cleanup_ok = False
                except BaseException as err:
                    cleanup_ok, stage_err = False, stage_err or err
                try:
                    if not cleanup_verified_scope(verified_unit, verified_cg_dir, systemctl=systemctl, deadline=cleanup_dl):
                        cleanup_ok = False
                except BaseException as err:
                    cleanup_ok, stage_err = False, stage_err or err
                if sys.exc_info()[0] is not None:
                    if stage_err is not None or not cleanup_ok:
                        diag(f"private desktop: scope cleanup incomplete after failure ({stage_err or verified_unit or unit})")
                elif stage_err is not None:
                    raise stage_err
                elif not cleanup_ok:
                    raise RuntimeError(f"failed to clean up transient scope {verified_unit or unit}")
        return latch.stop_exit_code()
    finally:
        _close_ready()
