import errno
import os
import secrets
import select
import signal
import socket
import struct
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

PEERCRED_STRUCT = struct.Struct("3i")
SO_PEERPIDFD = getattr(socket, "SO_PEERPIDFD", 77)
_UNSET: Any = object()


@dataclass(frozen=True)
class SysEnv:
    proc_root: Path = Path("/proc")
    cgroup_root: Path = Path("/sys/fs/cgroup")
    pidfd_open: Any = _UNSET
    pidfd_send: Any = _UNSET
    pidfd_poll: Callable[[int], list[tuple[int, int]]] | None = None
    uid: int | None = None

    def eff_uid(self) -> int:
        return os.getuid() if self.uid is None else self.uid

    def eff_open(self):
        return getattr(os, "pidfd_open", None) if self.pidfd_open is _UNSET else self.pidfd_open

    def eff_send(self):
        return getattr(signal, "pidfd_send_signal", None) if self.pidfd_send is _UNSET else self.pidfd_send


DEFAULT_SYS = SysEnv()


class ProcInspectError(Exception):
    """Raised when a same-UID /proc/<pid> entry fails inspection for reasons other than exit."""


def _log(msg: str) -> None:
    try:
        print(msg, file=sys.stderr)
    except OSError:
        pass


def _close_quiet(fd: int) -> None:
    if fd >= 0:
        try:
            os.close(fd)
        except OSError:
            pass


def ensure_default_sigchld() -> None:
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)


def read_bounded(path: Path, limit: int = 262144, *, strict: bool = False) -> bytes | None:
    try:
        fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC)
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ESRCH) or not strict:
            return None
        raise ProcInspectError(f"cannot open {path}: {err}") from err
    try:
        chunks = bytearray()
        while len(chunks) <= limit:
            try:
                part = os.read(fd, min(65536, limit + 1 - len(chunks)))
            except OSError as err:
                if err.errno in (errno.ENOENT, errno.ESRCH) or not strict:
                    return None
                raise ProcInspectError(f"cannot read {path}: {err}") from err
            if not part:
                return bytes(chunks)
            chunks.extend(part)
        if strict:
            raise ProcInspectError(f"oversized procfs file {path}")
        return None
    finally:
        os.close(fd)


def parse_stat(stat_bytes: bytes) -> tuple[bytes, int, int, bytes] | None:
    """Return `(state, pgrp, sid, starttime)` from `/proc/<pid>/stat`, or None."""
    idx = stat_bytes.rfind(b")")
    if idx < 0:
        return None
    fields = stat_bytes[idx + 1 :].split()
    if len(fields) <= 19:
        return None
    state, pgrp_raw, sid_raw, ticks = fields[0], fields[2], fields[3], fields[19]
    if not ticks.isdigit() or not pgrp_raw.lstrip(b"-").isdigit() or not sid_raw.lstrip(b"-").isdigit():
        return None
    return state, int(pgrp_raw), int(sid_raw), ticks


def read_unified_cgroup(pid: int | str = "self", *, sys_env: SysEnv = DEFAULT_SYS) -> str:
    raw = read_bounded(sys_env.proc_root / str(pid) / "cgroup", limit=16384)
    if not raw:
        raise RuntimeError(f"cannot read /proc/{pid}/cgroup")
    lines = [ln for ln in raw.decode("utf-8", errors="replace").splitlines() if ln]
    if len(lines) != 1 or not lines[0].startswith("0::"):
        raise RuntimeError("unified cgroup v2 hierarchy is required")
    rel = lines[0][3:].strip()
    if not rel.startswith("/") or ".." in Path(rel).parts:
        raise RuntimeError(f"invalid unified cgroup path: {rel!r}")
    return rel


def normalize_scope_prefix(scope_spec: str) -> tuple[str, ...]:
    if not isinstance(scope_spec, str) or not scope_spec.startswith("/") or len(Path(scope_spec).parts) < 2 or ".." in Path(scope_spec).parts:
        raise ValueError(f"invalid verified scope path: {scope_spec!r}")
    return Path(scope_spec).parts


def cgroup_within_scope(cg_parts: tuple[str, ...], scope_parts: tuple[str, ...]) -> bool:
    return len(cg_parts) >= len(scope_parts) and cg_parts[: len(scope_parts)] == scope_parts


class ManagedGroup:
    """Process-group leader observed exclusively via `waitid(WNOWAIT)` until `reap()`."""

    def __init__(self, proc: subprocess.Popen) -> None:
        self.proc = proc
        self.reaped_code: int | None = None
        self.zombie_code: int | None = None
        self.lost_ownership: bool = False

    @property
    def pid(self) -> int:
        return self.proc.pid

    def probe_ownership(self) -> str:
        if self.reaped_code is not None:
            return "reaped"
        if self.lost_ownership:
            return "lost"
        try:
            res = os.waitid(os.P_PID, self.proc.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            self.lost_ownership = True
            self.proc.returncode = 0 if self.proc.returncode is None else self.proc.returncode
            return "lost"
        if res is None:
            return "live"
        self.zombie_code = res.si_status if res.si_code == os.CLD_EXITED else 128 + res.si_status
        return "zombie"

    def exited_status(self) -> int | None:
        if self.reaped_code is not None:
            return self.reaped_code
        st = self.probe_ownership()
        return None if st == "live" else (self.zombie_code if st == "zombie" else 1)

    def reap(self, timeout: float = 1.0) -> int | None:
        if self.reaped_code is not None:
            return self.reaped_code
        if self.lost_ownership:
            return None
        end = time.monotonic() + max(0.05, timeout)
        while True:
            try:
                res = os.waitid(os.P_PID, self.proc.pid, os.WEXITED | os.WNOHANG)
            except ChildProcessError:
                self.lost_ownership = True
                self.proc.returncode = 0 if self.proc.returncode is None else self.proc.returncode
                return None
            if res is not None:
                self.proc.returncode = res.si_status if res.si_code == os.CLD_EXITED else -res.si_status
                self.reaped_code = res.si_status if res.si_code == os.CLD_EXITED else 128 + res.si_status
                return self.reaped_code
            if time.monotonic() >= end:
                return None
            time.sleep(min(0.02, max(0.005, end - time.monotonic())))


def stop_managed_groups(groups: list[ManagedGroup], *, grace_s: float = 1.0, deadline: float | None = None) -> bool:
    if not groups:
        return True
    now = time.monotonic()
    hard_dl = (now + 5.0) if deadline is None else deadline
    term_dl = min(now + grace_s, hard_dl)
    ok, active = True, []
    for g in groups:
        st = g.probe_ownership()
        if st == "lost":
            ok = False
            _log(f"private desktop: lost child ownership for group {g.pid}; skipping signal")
        elif st != "reaped":
            try:
                os.killpg(g.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            active.append(g)
    while active and time.monotonic() < term_dl:
        states = [g.probe_ownership() for g in active]
        if "lost" in states:
            ok = False
        if "live" not in states:
            break
        time.sleep(min(0.02, max(0.005, term_dl - time.monotonic())))
    for g in active:
        st = g.probe_ownership()
        if st == "lost":
            ok = False
        elif st != "reaped":
            try:
                os.killpg(g.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
    for g in active:
        if g.lost_ownership or g.reap(timeout=max(0.05, hard_dl - time.monotonic())) is None:
            ok = False
    return ok


def require_working_pidfd(*, sys_env: SysEnv = DEFAULT_SYS) -> None:
    open_fn, send_fn = sys_env.eff_open(), sys_env.eff_send()
    if open_fn is None or send_fn is None:
        raise RuntimeError("lazy private desktop requires Linux pidfd_open and pidfd_send_signal")
    if parse_stat(read_bounded(sys_env.proc_root / "self" / "stat", 16384) or b"") is None:
        raise RuntimeError(f"lazy private desktop requires readable procfs stat under {sys_env.proc_root}")
    try:
        fd = open_fn(os.getpid(), 0)
    except OSError as err:
        raise RuntimeError(f"lazy private desktop requires working pidfd_open: {err}") from err
    try:
        send_fn(fd, 0)
    except OSError as err:
        raise RuntimeError(f"lazy private desktop requires working pidfd_send_signal: {err}") from err
    finally:
        os.close(fd)


def stream_environ_has_markers(
    env_path: Path, want_id: bytes, want_rt: bytes, *, max_stream_bytes: int = 64 << 20, max_entry_bytes: int = 4 << 20
) -> bool | None:
    """Stream NUL-delimited `/proc/<pid>/environ` without a 256 KiB whole-file cap."""
    try:
        fd = os.open(env_path, os.O_RDONLY | os.O_CLOEXEC)
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ESRCH):
            return None
        raise ProcInspectError(f"cannot open {env_path}: {err}") from err
    found_id = found_rt = oversized = False
    total, carry = 0, bytearray()
    cap = max(len(want_id) + 1, len(want_rt) + 1, max_entry_bytes)
    try:
        while True:
            try:
                chunk = os.read(fd, 65536)
            except OSError as err:
                if err.errno in (errno.ENOENT, errno.ESRCH):
                    return None
                raise ProcInspectError(f"cannot read {env_path}: {err}") from err
            if not chunk:
                if carry and not oversized:
                    entry = bytes(carry)
                    found_id |= entry == want_id
                    found_rt |= entry == want_rt
                return found_id and found_rt
            total += len(chunk)
            if total > max_stream_bytes:
                raise ProcInspectError(f"environ stream exceeded {max_stream_bytes} bytes: {env_path}")
            parts = chunk.split(b"\0")
            for idx, piece in enumerate(parts):
                is_last = idx == len(parts) - 1
                if not oversized:
                    if len(carry) + len(piece) > cap:
                        carry.clear()
                        oversized = True
                    else:
                        carry.extend(piece)
                if not is_last:
                    if not oversized:
                        entry = bytes(carry)
                        found_id |= entry == want_id
                        found_rt |= entry == want_rt
                        if found_id and found_rt:
                            return True
                    carry.clear()
                    oversized = False
    finally:
        os.close(fd)


def pidfd_poll_exited(pfd: int, *, poll_fn=None) -> tuple[bool, str | None]:
    try:
        if poll_fn is not None:
            ev = poll_fn(pfd)
        else:
            poller = select.poll()
            poller.register(pfd, select.POLLIN)
            ev = poller.poll(0)
    except OSError as err:
        return False, f"pidfd poll failed: {err}"
    bad = getattr(select, "POLLERR", 0x08) | getattr(select, "POLLNVAL", 0x20)
    hup = getattr(select, "POLLHUP", 0x10)
    for fd, rev in ev:
        if fd != pfd:
            continue
        if rev & bad:
            return False, f"pidfd poll error event 0x{rev:x}"
        if rev & select.POLLIN:
            return True, None
        if rev & hup:
            return False, "indeterminate bare POLLHUP on pidfd without POLLIN"
    return False, None


def _verify_pid_incarnation(pid: int, ticks: bytes, *, uid: int, sys_env: SysEnv, strict: bool) -> bool | None:
    pdir = sys_env.proc_root / str(pid)
    try:
        st = os.stat(pdir)
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ESRCH):
            return None
        if strict:
            raise ProcInspectError(f"cannot stat {pdir}: {err}") from err
        return None
    if st.st_uid != uid:
        return False
    raw = read_bounded(pdir / "stat", 16384, strict=strict)
    if raw is None:
        return None
    parsed = parse_stat(raw)
    if parsed is None:
        if strict:
            raise ProcInspectError(f"malformed stat for {pdir}")
        return False
    return parsed[3] == ticks


def _classify_zombie_thread_group(pid: int, ticks: bytes, *, uid: int, sys_env: SysEnv, strict: bool) -> str:
    """Classify a `Z`/`X`/`x` task via kernel `pidfd` exit readiness (Linux 5.15 Tegra fix)."""
    if sys_env.proc_root != Path("/proc") and sys_env.pidfd_open is _UNSET:
        return "unknown"
    open_fn = sys_env.eff_open()
    if open_fn is None:
        return "unknown"
    try:
        pfd = open_fn(pid, 0)
    except OSError as err:
        return "dead" if err.errno in (errno.ESRCH, errno.ENOENT) else "unknown"
    try:
        inc = _verify_pid_incarnation(pid, ticks, uid=uid, sys_env=sys_env, strict=strict)
        if inc is not True:
            return "dead"
        exited, poll_err = pidfd_poll_exited(pfd, poll_fn=sys_env.pidfd_poll)
        return "unknown" if poll_err is not None else ("dead" if exited else "live_siblings")
    finally:
        os.close(pfd)


def _read_cgroup_parts(pdir: Path, *, strict: bool) -> tuple[tuple[str, ...] | None, bool]:
    raw = read_bounded(pdir / "cgroup", 16384, strict=strict)
    if raw is None:
        return None, True
    lines = [ln for ln in raw.decode("utf-8", errors="replace").splitlines() if ln]
    if len(lines) != 1 or not lines[0].startswith("0::") or not (rel := lines[0][3:].strip()).startswith("/") or ".." in Path(rel).parts:
        if strict:
            raise ProcInspectError(f"invalid cgroup for {pdir}")
        return None, False
    return Path(rel).parts, False


def match_session_orphan(
    pid: int, *, uid: int, want_id: bytes, want_rt: bytes, exclude_pgids: set[int] | None = None,
    min_starttime: int | None = None, scope_unit: str | None = None, sys_env: SysEnv = DEFAULT_SYS, strict: bool = False,
) -> bytes | None:
    scope_parts = normalize_scope_prefix(scope_unit) if scope_unit is not None else None
    pdir = sys_env.proc_root / str(pid)
    try:
        st = os.stat(pdir)
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ESRCH) or not strict:
            return None
        raise ProcInspectError(f"cannot stat {pdir}: {err}") from err
    if st.st_uid != uid:
        return None
    raw_stat = read_bounded(pdir / "stat", 16384, strict=strict)
    if raw_stat is None:
        return None
    parsed = parse_stat(raw_stat)
    if parsed is None:
        if strict:
            raise ProcInspectError(f"malformed stat for {pdir}")
        return None
    state, pgrp, _sid, ticks = parsed
    if (exclude_pgids and pgrp in exclude_pgids) or (min_starttime is not None and int(ticks) < min_starttime):
        return None

    zombie_state = _classify_zombie_thread_group(pid, ticks, uid=uid, sys_env=sys_env, strict=strict) if state in (b"Z", b"X", b"x") else None
    if zombie_state == "dead":
        return None

    cg_parts: tuple[str, ...] | None = None
    if scope_parts is not None:
        cg_parts, vanished = _read_cgroup_parts(pdir, strict=strict)
        if vanished:
            return None
        if cg_parts is not None and cgroup_within_scope(cg_parts, scope_parts):
            return ticks

    if zombie_state == "live_siblings":
        if cg_parts is not None:
            return None
        if strict:
            raise ProcInspectError(f"zombie leader {pid} still has live sibling threads")
        return None
    try:
        matched = stream_environ_has_markers(pdir / "environ", want_id, want_rt)
    except ProcInspectError:
        if cg_parts is not None:
            return None
        if strict:
            raise
        return None
    return ticks if matched else None


def _scan_with_errors(
    app_id: str, runtime: Path, *, exclude_pids: set[int] | None = None, exclude_pgids: set[int] | None = None,
    min_starttime: int | None = None, scope_unit: str | None = None, sys_env: SysEnv = DEFAULT_SYS, strict_proc: bool = False,
) -> tuple[dict[int, bytes], list[str]]:
    my_uid = sys_env.eff_uid()
    skip = {os.getpid()} | (exclude_pids or set())
    want_id, want_rt = f"KMSCUA_APP_ID={app_id}".encode(), b"XDG_RUNTIME_DIR=" + os.fsencode(runtime)
    found: dict[int, bytes] = {}
    errors: list[str] = []
    try:
        names = os.listdir(sys_env.proc_root)
    except OSError:
        if strict_proc:
            raise
        return found, errors
    for entry in names:
        if not entry.isdigit() or (pid := int(entry)) in skip:
            continue
        try:
            ticks = match_session_orphan(
                pid, uid=my_uid, want_id=want_id, want_rt=want_rt, exclude_pgids=exclude_pgids,
                min_starttime=min_starttime, scope_unit=scope_unit, sys_env=sys_env, strict=strict_proc,
            )
            if ticks is not None:
                found[pid] = ticks
        except ProcInspectError as err:
            errors.append(str(err))
    return found, errors


def scan_session_orphans(
    app_id: str, runtime: Path, *, exclude_pids: set[int] | None = None, exclude_pgids: set[int] | None = None,
    min_starttime: int | None = None, scope_unit: str | None = None, sys_env: SysEnv = DEFAULT_SYS, strict_proc: bool = False,
) -> dict[int, bytes]:
    found, errors = _scan_with_errors(
        app_id, runtime, exclude_pids=exclude_pids, exclude_pgids=exclude_pgids,
        min_starttime=min_starttime, scope_unit=scope_unit, sys_env=sys_env, strict_proc=strict_proc,
    )
    if strict_proc and errors:
        raise OSError(errno.EACCES, "; ".join(errors[:3]))
    return found


def sweep_session_orphans(
    app_id: str, runtime: Path, *, exclude_pids: set[int] | None = None, exclude_pgids: set[int] | None = None,
    min_starttime: int | None = None, scope_unit: str | None = None, grace_s: float = 1.0, deadline: float | None = None,
    sys_env: SysEnv = DEFAULT_SYS, scan_fn: Callable[[], dict[int, bytes]] | None = None, require_pidfd: bool = False,
) -> bool:
    if scope_unit is not None:
        normalize_scope_prefix(scope_unit)
    open_fn, send_fn = sys_env.eff_open(), sys_env.eff_send()
    if open_fn is None or send_fn is None:
        _log("private desktop: pidfd unavailable" + ("; failing teardown" if require_pidfd else "; skipping sweep"))
        return not require_pidfd

    my_uid = sys_env.eff_uid()
    real_proc = sys_env.proc_root == Path("/proc") and sys_env.pidfd_open is _UNSET and sys_env.pidfd_poll is None
    scan_errors: list[str] = []
    warned = signal_failed = False
    pinned: dict[tuple[int, bytes], int] = {}
    termed: set[tuple[int, bytes]] = set()
    exited: set[tuple[int, bytes]] = set()
    now = time.monotonic()
    hard_dl = (now + 3.0) if deadline is None else deadline
    term_dl = min(now + grace_s, max(now, hard_dl - min(0.25, max(0.05, max(0.0, hard_dl - now) * 0.25))))

    def _note_err(msg: str) -> None:
        nonlocal warned, signal_failed
        if not warned:
            warned = True
            _log(msg)
        if require_pidfd:
            signal_failed = True

    def _do_scan() -> dict[int, bytes]:
        try:
            if scan_fn is not None:
                raw = scan_fn()
            else:
                known = set()
                for pid_k, ticks_k in (*pinned.keys(), *exited):
                    try:
                        if _verify_pid_incarnation(pid_k, ticks_k, uid=my_uid, sys_env=sys_env, strict=require_pidfd) is True:
                            known.add(pid_k)
                    except (ProcInspectError, OSError) as err:
                        scan_errors.append(str(err))
                raw, errs = _scan_with_errors(
                    app_id, runtime, exclude_pids=(exclude_pids or set()) | known, exclude_pgids=exclude_pgids,
                    min_starttime=min_starttime, scope_unit=scope_unit, sys_env=sys_env, strict_proc=require_pidfd,
                )
                scan_errors.extend(errs)
            return {p: t for p, t in raw.items() if (p, t) not in exited}
        except (ProcInspectError, OSError) as err:
            scan_errors.append(str(err))
            return {}

    def _prune() -> None:
        for key, pfd in list(pinned.items()):
            done, err = pidfd_poll_exited(pfd, poll_fn=sys_env.pidfd_poll)
            if err:
                _note_err(f"private desktop: pidfd poll warning: {err}")
            if done:
                exited.add(key)
                _close_quiet(pinned.pop(key, -1))

    def _pin(pid: int, ticks: bytes) -> int | None:
        key = (pid, ticks)
        if key in exited:
            return None
        if key in pinned:
            return pinned[key]
        try:
            fd = open_fn(pid, 0)
        except OSError as err:
            if err.errno in (errno.ESRCH, errno.ENOENT):
                return None
            raise
        try:
            try:
                os.set_inheritable(fd, False)
            except OSError:
                pass
            if _verify_pid_incarnation(pid, ticks, uid=my_uid, sys_env=sys_env, strict=require_pidfd) is not True:
                _close_quiet(fd)
                return None
            if real_proc:
                done, err = pidfd_poll_exited(fd, poll_fn=sys_env.pidfd_poll)
                if err:
                    _note_err(f"private desktop: pidfd poll warning: {err}")
                if done:
                    exited.add(key)
                    _close_quiet(fd)
                    return None
            pinned[key] = fd
            return fd
        except BaseException:
            _close_quiet(fd)
            raise

    def _send(key: tuple[int, bytes], pfd: int, sig: int) -> bool:
        try:
            send_fn(pfd, sig)
            return True
        except OSError as err:
            if err.errno == errno.ESRCH:
                exited.add(key)
                _close_quiet(pinned.pop(key, -1))
                return False
            raise

    def _finish(ok: bool) -> bool:
        if require_pidfd and (scan_errors or signal_failed):
            if scan_errors:
                _log(f"private desktop: orphan inspection failed: {scan_errors[0]}")
            return False
        return ok

    try:
        for sig in (signal.SIGTERM, signal.SIGKILL):
            phase_dl = term_dl if sig == signal.SIGTERM else min(hard_dl, time.monotonic() + 0.45)
            empty = 0
            remaining: dict[int, bytes] = {}
            while True:
                remaining = _do_scan()
                for pid, ticks in remaining.items():
                    key = (pid, ticks)
                    if sig == signal.SIGTERM and key in termed:
                        continue
                    try:
                        pfd = _pin(pid, ticks)
                        if sig == signal.SIGTERM and pfd is not None and _send(key, pfd, sig):
                            termed.add(key)
                    except (OSError, ProcInspectError) as err:
                        if sig == signal.SIGTERM and not require_pidfd and isinstance(err, OSError) and err.errno == errno.ENOSYS:
                            return True
                        _note_err(f"private desktop: pidfd warning: {err}")
                if sig == signal.SIGKILL:
                    for key, pfd in list(pinned.items()):
                        try:
                            _send(key, pfd, signal.SIGKILL)
                        except (OSError, ProcInspectError) as err:
                            _note_err(f"private desktop: pidfd kill warning: {err}")
                _prune()
                if not remaining and not pinned:
                    empty += 1
                    if empty >= 2:
                        return _finish(True)
                else:
                    empty = 0
                if time.monotonic() >= phase_dl:
                    break
                time.sleep(min(0.03 if (not remaining and not pinned) else 0.06, max(0.005, phase_dl - time.monotonic())))
    except (OSError, ProcInspectError) as err:
        _log(f"private desktop: orphan scan failed: {err}")
        return not require_pidfd
    finally:
        live_left = len(pinned)
        for pfd in list(pinned.values()):
            _close_quiet(pfd)
        pinned.clear()
    if remaining or live_left:
        _log(f"private desktop: {max(len(remaining), live_left)} detached process(es) survived teardown")
        return False
    return _finish(True)


class RegisteredRuns:
    """Tracks `pidfd`s for `control DIR run -- PROGRAM` peers verified before `execvpe`."""

    def __init__(self) -> None:
        self._entries: list[tuple[int, int, bytes]] = []

    @staticmethod
    def _probe(pfd: int, pid: int, ticks: bytes, *, sys_env: SysEnv = DEFAULT_SYS) -> str:
        exited, err = pidfd_poll_exited(pfd, poll_fn=sys_env.pidfd_poll)
        if err is not None:
            return "indeterminate"
        if exited:
            return "exited"
        parsed = parse_stat(read_bounded(sys_env.proc_root / str(pid) / "stat", 16384) or b"")
        return "alive" if (parsed is not None and parsed[3] == ticks) else "indeterminate"

    @staticmethod
    def _check_scope(pid: int, scope_unit: str, sys_env: SysEnv) -> None:
        rel = read_unified_cgroup(pid, sys_env=sys_env)
        ok = cgroup_within_scope(Path(rel).parts, Path(scope_unit).parts) if scope_unit.startswith("/") else Path(rel).name == scope_unit
        if not ok or not (sys_env.cgroup_root / rel.lstrip("/")).is_dir():
            raise RuntimeError(f"launch registration peer is not inside scope {scope_unit}")

    def close_all(self) -> None:
        entries, self._entries = self._entries, []
        for pfd, _, _ in entries:
            _close_quiet(pfd)

    def register(
        self, client: socket.socket, *, scope_unit: str | None,
        send_fn: Callable[[socket.socket, bytes, float], None],
        recv_fn: Callable[[socket.socket, int, float], bytes],
        check_live: Callable[[], None], sys_env: SysEnv = DEFAULT_SYS,
    ) -> None:
        check_live()
        uid = sys_env.eff_uid()
        peer_pid, peer_uid, _ = PEERCRED_STRUCT.unpack(client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, PEERCRED_STRUCT.size))
        if peer_uid != uid or peer_pid <= 0 or peer_pid == os.getpid():
            raise ValueError("invalid peer credentials for launch registration")
        pfd = -1
        try:
            if sys_env.proc_root == Path("/proc") and sys_env.pidfd_open is _UNSET:
                try:
                    raw_pfd = client.getsockopt(socket.SOL_SOCKET, SO_PEERPIDFD, 4)
                    if len(raw_pfd) == 4 and (cand := struct.unpack("=i", raw_pfd)[0]) >= 0:
                        pfd = cand
                        os.set_inheritable(pfd, False)
                except OSError as err:
                    if err.errno not in (errno.ENOPROTOOPT, errno.EINVAL, errno.ENOSYS, errno.EOPNOTSUPP):
                        raise
            if pfd < 0:
                open_fn = sys_env.eff_open()
                if open_fn is None:
                    raise RuntimeError("pidfd_open unavailable for launch registration")
                pfd = open_fn(peer_pid, 0)
                os.set_inheritable(pfd, False)
            if os.stat(sys_env.proc_root / str(peer_pid)).st_uid != uid:
                raise ValueError("launch registration peer UID mismatch")
            parsed = parse_stat(read_bounded(sys_env.proc_root / str(peer_pid) / "stat", 16384) or b"")
            if parsed is None or parsed[0] in (b"Z", b"X", b"x") or parsed[2] <= 0:
                raise RuntimeError("launch registration peer is not an active process")
            ticks = parsed[3]
            if self._probe(pfd, peer_pid, ticks, sys_env=sys_env) != "alive":
                raise RuntimeError("launch registration peer exited before handshake")
            if scope_unit is not None:
                self._check_scope(peer_pid, scope_unit, sys_env)
            check_live()
            nonce = secrets.token_hex(16).encode("ascii")
            send_fn(client, b"?" + nonce + b"\n", time.monotonic() + 2.0)
            if recv_fn(client, 128, time.monotonic() + 2.0) != nonce + b"\n":
                raise ValueError("launch registration live handshake mismatch")
            check_live()
            if self._probe(pfd, peer_pid, ticks, sys_env=sys_env) != "alive":
                raise RuntimeError("launch registration peer exited during handshake")
            if scope_unit is not None:
                self._check_scope(peer_pid, scope_unit, sys_env)
            self._entries = [(f, p, t) for f, p, t in self._entries if not (self._probe(f, p, t, sys_env=sys_env) == "exited" and (_close_quiet(f) or True))]
            if any(ep == peer_pid and et == ticks for _, ep, et in self._entries):
                _close_quiet(pfd)
                return
            self._entries.append((pfd, peer_pid, ticks))
        except BaseException:
            _close_quiet(pfd)
            raise

    def stop_all(self, *, grace_s: float = 0.8, deadline: float | None = None, sys_env: SysEnv = DEFAULT_SYS) -> bool:
        if not self._entries:
            return True
        send_fn = sys_env.eff_send()
        if send_fn is None:
            return False
        now = time.monotonic()
        hard_dl = (now + 3.0) if deadline is None else deadline
        term_dl = min(now + grace_s, max(now, hard_dl - min(0.25, max(0.05, (hard_dl - now) * 0.25))))
        ok, done = True, set()

        def _chk(pfd: int, pid: int, ticks: bytes) -> str:
            nonlocal ok
            if pfd in done:
                return "exited"
            st = self._probe(pfd, pid, ticks, sys_env=sys_env)
            if st == "exited":
                done.add(pfd)
            elif st == "indeterminate":
                ok = False
            return st

        for sig in (signal.SIGTERM, signal.SIGKILL):
            wait_to = term_dl if sig == signal.SIGTERM else max(time.monotonic() + 0.05, min(hard_dl, time.monotonic() + 0.5))
            for pfd, pid, ticks in self._entries:
                if _chk(pfd, pid, ticks) != "exited":
                    try:
                        send_fn(pfd, sig)
                    except OSError as err:
                        if err.errno == errno.ESRCH:
                            done.add(pfd)
                        else:
                            ok = False
            while time.monotonic() < wait_to and not all(_chk(f, p, t) == "exited" for f, p, t in self._entries):
                time.sleep(min(0.02, max(0.005, wait_to - time.monotonic())))
        still = []
        for pfd, pid, ticks in self._entries:
            if _chk(pfd, pid, ticks) == "exited":
                _close_quiet(pfd)
            else:
                ok = False
                still.append((pfd, pid, ticks))
        self._entries = still
        return ok
