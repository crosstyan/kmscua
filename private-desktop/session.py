import errno
import fcntl
import os
import re
import secrets
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

MAX_UNIX_PATH = 107
MAX_APP_ENV_BYTES = 4096
MAX_XDG_RUNTIME_BASE = MAX_UNIX_PATH - len("/cua-12345678/sway-ipc.4294967295.4194304.sock")
SAFE_PATH_RE = re.compile(r"^[A-Za-z0-9_./-]+$")
APP_ID_RE = re.compile(r"^[0-9a-f]{32}$")
DISPLAY_RE = re.compile(r"^:[0-9]+$")
MEM_SIZE_RE = re.compile(r"^([1-9][0-9]*)([MG])$")
MAX_MEM_LIMIT_BYTES = 1024 << 30
O_PATH = getattr(os, "O_PATH", 0o10000000)
PEERCRED_STRUCT = struct.Struct("3i")

GUEST_BASE_ENV = ("PATH", "USER", "LANG", "LC_ALL", "TZ")


def check_unix_path(path: Path) -> bytes:
    raw = os.fsencode(path)
    if b"\0" in raw or not (1 <= len(raw) <= MAX_UNIX_PATH):
        raise ValueError(f"Unix socket path exceeds {MAX_UNIX_PATH} bytes: {path}")
    return raw


def normalize_no_resolve(raw_path: Path) -> Path:
    text = os.fspath(raw_path)
    if not text or "\0" in text:
        raise ValueError("invalid empty or NUL path")
    parts = Path(text).parts
    if ".." in parts:
        raise ValueError(f"dot-dot traversal refused in path: {raw_path}")
    return Path(os.path.abspath(text))


def validate_ancestors(path: Path, uid: int, *, allow_missing_leaf: bool = False) -> None:
    if not path.is_absolute():
        raise ValueError(f"expected an absolute path: {path}")
    current = Path("/")
    parts = path.parts[1:]
    for index, part in enumerate(parts):
        current = current / part
        is_leaf = index == len(parts) - 1
        try:
            st = os.lstat(current)
        except FileNotFoundError:
            if is_leaf and allow_missing_leaf:
                return
            raise
        if stat.S_ISLNK(st.st_mode):
            raise ValueError(f"symlink component refused in session path: {current}")
        if not stat.S_ISDIR(st.st_mode):
            if is_leaf:
                raise ValueError(f"expected a directory at {current}")
            raise ValueError(f"non-directory ancestor in path: {current}")
        if not is_leaf:
            if st.st_uid not in (0, uid):
                raise ValueError(f"untrusted ancestor owner on {current}")
            if (st.st_mode & 0o022) and not (st.st_mode & stat.S_ISVTX):
                raise ValueError(f"writable non-sticky ancestor refused: {current}")


@dataclass
class OwnedDir:
    path: Path
    fd: int
    dev: int
    ino: int
    created: bool = False
    locked: bool = False

    def matches_path(self) -> bool:
        try:
            st = os.lstat(self.path)
        except OSError:
            return False
        return stat.S_ISDIR(st.st_mode) and (st.st_dev, st.st_ino) == (self.dev, self.ino)

    def close(self) -> None:
        if self.fd >= 0:
            fd, self.fd = self.fd, -1
            os.close(fd)

    def remove_tree_if_same(self) -> None:
        try:
            if not self.matches_path():
                if self.path.exists():
                    print(
                        f"private desktop: leaving replaced runtime path untouched: {self.path}",
                        file=sys.stderr,
                    )
                return
            shutil.rmtree(self.path)
        except FileNotFoundError:
            pass
        finally:
            self.close()

    def remove_empty_if_created(self) -> None:
        try:
            if self.created and self.matches_path():
                try:
                    os.rmdir(self.path)
                except OSError:
                    pass
        finally:
            self.close()


def open_session_dir(
    raw_path: Path,
    *,
    create: bool = False,
    lock: bool = False,
    check_sockets: bool = True,
) -> OwnedDir:
    uid = os.getuid()
    if create or lock:
        os.umask(0o077)
    path = normalize_no_resolve(raw_path)
    if check_sockets:
        check_unix_path(path / "control.sock")
        check_unix_path(path / "preview.sock")
    validate_ancestors(path, uid, allow_missing_leaf=create)
    created = False
    if create and not os.path.lexists(path):
        try:
            os.mkdir(path, 0o700)
            created = True
        except FileExistsError:
            created = False
    try:
        fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    except OSError as error:
        raise ValueError(f"cannot open session directory {path}: {error}") from error
    try:
        st = os.fstat(fd)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid or (st.st_mode & 0o077):
            raise ValueError("session directory must be owned by you with mode 0700")
        lst = os.lstat(path)
        if (lst.st_dev, lst.st_ino) != (st.st_dev, st.st_ino):
            raise ValueError("session directory changed during open")
        if lock:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError as error:
                raise RuntimeError(f"session directory already in use: {path}") from error
        return OwnedDir(path=path, fd=fd, dev=st.st_dev, ino=st.st_ino, created=created, locked=lock)
    except BaseException:
        os.close(fd)
        if created:
            try:
                os.rmdir(path)
            except OSError:
                pass
        raise


def _allocate_locked_tempdir(base: Path, prefix: str) -> OwnedDir:
    uid = os.getuid()
    os.umask(0o077)
    validate_ancestors(base, uid, allow_missing_leaf=False)
    created_path = Path(tempfile.mkdtemp(prefix=prefix, dir=str(base)))
    text = str(created_path)
    if not SAFE_PATH_RE.fullmatch(text) or ".." in created_path.parts:
        shutil.rmtree(created_path, ignore_errors=True)
        raise ValueError(f"unsafe generated runtime path: {created_path}")
    fd = os.open(created_path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        os.fchmod(fd, 0o700)
        st = os.fstat(fd)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid or (st.st_mode & 0o077):
            raise RuntimeError(f"generated directory has unexpected ownership/mode: {created_path}")
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return OwnedDir(
            path=created_path,
            fd=fd,
            dev=st.st_dev,
            ino=st.st_ino,
            created=True,
            locked=True,
        )
    except BaseException:
        os.close(fd)
        shutil.rmtree(created_path, ignore_errors=True)
        raise


def _usable_xdg_runtime_base() -> Path | None:
    raw = os.environ.get("XDG_RUNTIME_DIR")
    if not raw:
        return None
    uid = os.getuid()
    try:
        if "\0" in raw or ".." in Path(raw).parts:
            raise ValueError("contains traversal or NUL")
        base = Path(raw)
        if not base.is_absolute():
            raise ValueError("not absolute")
        text = str(base)
        if not SAFE_PATH_RE.fullmatch(text):
            raise ValueError("contains unsafe characters")
        if len(os.fsencode(base)) > MAX_XDG_RUNTIME_BASE:
            raise ValueError("path too long for private Wayland/Sway sockets")
        validate_ancestors(base, uid, allow_missing_leaf=False)
        st = os.lstat(base)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid or (st.st_mode & 0o077):
            raise ValueError("must be a mode-0700 directory owned by current UID")
        return base
    except (OSError, ValueError) as reason:
        print(
            f"private desktop: ignoring XDG_RUNTIME_DIR ({reason}); falling back to /tmp",
            file=sys.stderr,
        )
        return None


def allocate_runtime_and_home() -> tuple[OwnedDir, OwnedDir]:
    xdg_base = _usable_xdg_runtime_base()
    runtime: OwnedDir | None = None
    if xdg_base is not None:
        try:
            runtime = _allocate_locked_tempdir(xdg_base, "cua-")
        except (OSError, ValueError, RuntimeError) as reason:
            print(
                f"private desktop: XDG_RUNTIME_DIR unusable ({reason}); falling back to /tmp",
                file=sys.stderr,
            )
    if runtime is None:
        runtime = _allocate_locked_tempdir(Path("/tmp"), "cua-rt-")
    try:
        check_unix_path(runtime.path / "sway-ipc.4294967295.4194304.sock")
        home = _allocate_locked_tempdir(Path("/tmp"), "cua-home-")
    except BaseException:
        runtime.remove_tree_if_same()
        raise
    return runtime, home


@dataclass
class PinnedSocket:
    owner_dir: OwnedDir
    name: str
    fd: int
    dev: int
    ino: int
    uid: int

    @property
    def path(self) -> Path:
        return self.owner_dir.path / self.name

    def matches(self) -> bool:
        if self.owner_dir.fd < 0 or not self.owner_dir.matches_path():
            return False
        try:
            cur = os.stat(self.name, dir_fd=self.owner_dir.fd, follow_symlinks=False)
        except OSError:
            return False
        return (
            stat.S_ISSOCK(cur.st_mode)
            and cur.st_uid == self.uid
            and (cur.st_dev, cur.st_ino) == (self.dev, self.ino)
        )

    def require_match(self, label: str = "private session replaced") -> None:
        if not self.matches():
            raise RuntimeError(label)

    def close(self) -> None:
        if self.fd >= 0:
            fd, self.fd = self.fd, -1
            os.close(fd)

    def unlink_if_same(self) -> None:
        try:
            if self.owner_dir.fd < 0:
                return
            try:
                cur = os.stat(self.name, dir_fd=self.owner_dir.fd, follow_symlinks=False)
            except FileNotFoundError:
                return
            if (cur.st_dev, cur.st_ino) == (self.dev, self.ino):
                try:
                    os.unlink(self.name, dir_fd=self.owner_dir.fd)
                except FileNotFoundError:
                    pass
            else:
                print(
                    f"private desktop: leaving replaced socket untouched: {self.path}",
                    file=sys.stderr,
                )
        finally:
            self.close()

    def connect(self, timeout: float = 20.0) -> tuple[socket.socket, int]:
        check_unix_path(self.path)
        self.require_match()
        client = socket.socket(socket.AF_UNIX)
        try:
            client.settimeout(timeout)
            client.connect(str(self.path))
            raw_cred = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, PEERCRED_STRUCT.size)
            peer_pid, peer_uid, _ = PEERCRED_STRUCT.unpack(raw_cred)
            if peer_uid != self.uid:
                raise RuntimeError("private socket peer UID mismatch")
            self.require_match()
            return client, peer_pid
        except BaseException:
            client.close()
            raise


def _clear_stale_socket(owner_dir: OwnedDir, name: str, uid: int) -> None:
    try:
        st = os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
    except FileNotFoundError:
        return
    if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid:
        raise RuntimeError(f"refusing to overwrite existing entry: {owner_dir.path / name}")
    probe = socket.socket(socket.AF_UNIX)
    probe.setblocking(False)
    try:
        probe.connect(str(owner_dir.path / name))
    except ConnectionRefusedError:
        pass
    except BlockingIOError as error:
        raise RuntimeError(f"socket already in use: {owner_dir.path / name}") from error
    except OSError as error:
        raise RuntimeError(f"cannot replace socket {owner_dir.path / name}: {error}") from error
    else:
        raise RuntimeError(f"socket already in use: {owner_dir.path / name}")
    finally:
        probe.close()
    cur = os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
    if (cur.st_dev, cur.st_ino) != (st.st_dev, st.st_ino):
        raise RuntimeError(f"socket changed during startup check: {owner_dir.path / name}")
    os.unlink(name, dir_fd=owner_dir.fd)


def bind_pinned_socket(owner_dir: OwnedDir, name: str) -> tuple[socket.socket, PinnedSocket]:
    uid = os.getuid()
    full_path = owner_dir.path / name
    check_unix_path(full_path)
    _clear_stale_socket(owner_dir, name, uid)
    listener = socket.socket(socket.AF_UNIX)
    try:
        listener.bind(str(full_path))
        os.chmod(name, 0o600, dir_fd=owner_dir.fd, follow_symlinks=False)
        pin_fd = os.open(name, O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=owner_dir.fd)
        try:
            st = os.fstat(pin_fd)
            if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid:
                raise RuntimeError(f"bound entry is not an owned Unix socket: {full_path}")
        except BaseException:
            os.close(pin_fd)
            raise
        pin = PinnedSocket(
            owner_dir=owner_dir,
            name=name,
            fd=pin_fd,
            dev=st.st_dev,
            ino=st.st_ino,
            uid=uid,
        )
        return listener, pin
    except BaseException:
        listener.close()
        raise


def open_pinned_socket(owner_dir: OwnedDir, name: str) -> PinnedSocket:
    uid = os.getuid()
    full_path = owner_dir.path / name
    check_unix_path(full_path)
    pin_fd = os.open(name, O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=owner_dir.fd)
    try:
        st = os.fstat(pin_fd)
        if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid:
            raise ValueError(f"expected your own Unix socket at {full_path}")
    except BaseException:
        os.close(pin_fd)
        raise
    return PinnedSocket(
        owner_dir=owner_dir,
        name=name,
        fd=pin_fd,
        dev=st.st_dev,
        ino=st.st_ino,
        uid=uid,
    )


def build_guest_env(
    *,
    runtime: Path,
    home: Path,
    local_deps: Path,
    dbus_name: str = "bus",
    wayland_path: Path | None = None,
    sway_path: Path | None = None,
    display: str | None = None,
    app_id: str | None = None,
    base_env: dict[str, str] | None = None,
) -> dict[str, str]:
    src = os.environ if base_env is None else base_env
    env = {k: src[k] for k in GUEST_BASE_ENV if k in src}
    env.update(
        HOME=str(home),
        XDG_RUNTIME_DIR=str(runtime),
        XDG_SESSION_TYPE="wayland",
        DBUS_SESSION_BUS_ADDRESS=f"unix:path={runtime / dbus_name}",
        GTK_USE_PORTAL="0",
        GDK_BACKEND="wayland",
        QT_QPA_PLATFORM="wayland",
        MOZ_ENABLE_WAYLAND="1",
        GSK_RENDERER="cairo",
        GTK_A11Y="none",
        WLR_BACKENDS="headless",
        WLR_RENDERER="pixman",
        WLR_HEADLESS_OUTPUTS="1",
        WLR_LIBINPUT_NO_DEVICES="1",
    )
    if local_deps.is_dir():
        path_tail = env.get("PATH", "")
        env["PATH"] = f"{local_deps}/bin:{path_tail}" if path_tail else f"{local_deps}/bin"
        env["LD_LIBRARY_PATH"] = str(local_deps / "lib")
    if sway_path is not None:
        env["SWAYSOCK"] = str(sway_path)
    if wayland_path is not None:
        env["WAYLAND_DISPLAY"] = str(wayland_path)
    if display is not None:
        env["DISPLAY"] = display
        for key in ("GDK_BACKEND", "QT_QPA_PLATFORM", "MOZ_ENABLE_WAYLAND"):
            env.pop(key, None)
    if app_id is not None:
        env["KMSCUA_APP_ID"] = app_id
    return env


def new_app_id() -> str:
    return secrets.token_hex(16)


def count_sway_windows(tree: object) -> int:
    if not isinstance(tree, dict):
        raise RuntimeError("invalid Sway tree root")
    stack: list[object] = [tree]
    seen_ids: set[int] = set()
    count = 0
    while stack:
        node = stack.pop()
        if not isinstance(node, dict):
            raise RuntimeError("invalid Sway tree node")
        nodes = node.get("nodes", [])
        floating = node.get("floating_nodes", [])
        if not isinstance(nodes, list) or not isinstance(floating, list):
            raise RuntimeError("invalid Sway tree children")
        ntype = node.get("type")
        if ntype in ("con", "floating_con"):
            pid = node.get("pid")
            has_pid = isinstance(pid, int) and not isinstance(pid, bool) and pid > 0
            app_id = node.get("app_id")
            has_app_id = isinstance(app_id, str) and len(app_id) > 0
            shell = node.get("shell")
            has_shell = isinstance(shell, str) and len(shell) > 0
            win_id = node.get("window")
            has_x11_win = isinstance(win_id, int) and not isinstance(win_id, bool) and win_id > 0
            if has_pid or has_app_id or has_shell or has_x11_win:
                nid = node.get("id")
                if isinstance(nid, int) and not isinstance(nid, bool):
                    if nid not in seen_ids:
                        seen_ids.add(nid)
                        count += 1
                else:
                    count += 1
                continue
        stack.extend(nodes)
        stack.extend(floating)
    return count


def _validate_private_dir_field(value: object, field: str, uid: int) -> Path:
    if not isinstance(value, str) or not value or not SAFE_PATH_RE.fullmatch(value):
        raise ValueError(f"invalid app-env {field}")
    path = Path(value)
    if not path.is_absolute() or ".." in path.parts:
        raise ValueError(f"app-env {field} must be a normalized absolute path")
    owned = open_session_dir(path, create=False, lock=False, check_sockets=False)
    owned.close()
    return owned.path


def _validate_socket_basename(runtime_dir: OwnedDir, value: object, field: str, uid: int) -> str:
    if (
        not isinstance(value, str)
        or not value
        or "/" in value
        or "\0" in value
        or value in (".", "..")
    ):
        raise ValueError(f"invalid app-env {field} basename")
    check_unix_path(runtime_dir.path / value)
    try:
        st = os.stat(value, dir_fd=runtime_dir.fd, follow_symlinks=False)
    except OSError as error:
        raise ValueError(f"missing private socket for {field}: {error}") from error
    if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid:
        raise ValueError(f"expected owned Unix socket for {field}")
    return value


def validate_app_env(raw: bytes) -> dict:
    import json

    if not raw or len(raw) > MAX_APP_ENV_BYTES:
        raise ValueError("invalid or oversized app-env response")
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError(f"malformed app-env JSON: {error}") from error
    if not isinstance(data, dict) or data.get("v") != 1:
        raise ValueError("unsupported app-env version")
    app_id = data.get("id")
    if not isinstance(app_id, str) or not APP_ID_RE.fullmatch(app_id):
        raise ValueError("invalid app-env id")

    uid = os.getuid()
    runtime_path = _validate_private_dir_field(data.get("runtime"), "runtime", uid)
    home_raw = data.get("home", data.get("runtime"))
    home_path = _validate_private_dir_field(home_raw, "home", uid)

    rt_dir = open_session_dir(runtime_path, create=False, lock=False, check_sockets=False)
    try:
        wayland = _validate_socket_basename(rt_dir, data.get("wayland"), "wayland", uid)
        sway = _validate_socket_basename(rt_dir, data.get("sway"), "sway", uid)
        dbus_raw = data.get("dbus", "bus")
        dbus = _validate_socket_basename(rt_dir, dbus_raw, "dbus", uid)
    finally:
        rt_dir.close()

    display = data.get("display")
    if display is not None:
        if not isinstance(display, str) or not DISPLAY_RE.fullmatch(display):
            raise ValueError("invalid app-env display")

    scope = data.get("scope")
    if scope is not None:
        if not isinstance(scope, str) or scope != f"cua-{app_id}.scope":
            raise ValueError("invalid app-env scope")

    return {
        "v": 1,
        "id": app_id,
        "runtime": runtime_path,
        "home": home_path,
        "wayland": wayland,
        "sway": sway,
        "dbus": dbus,
        "display": display,
        "scope": scope,
    }


def parse_memory_limit(raw: str, *, allow_zero: bool = False) -> tuple[str, int]:
    if not isinstance(raw, str):
        raise ValueError("expected memory size string")
    if allow_zero and raw == "0":
        return "0", 0
    m = MEM_SIZE_RE.fullmatch(raw)
    if not m:
        allowed = "0 or positive integer with M or G" if allow_zero else "positive integer with M or G"
        raise ValueError(f"invalid memory limit {raw!r} (expected {allowed})")
    count = int(m.group(1))
    scale = (1 << 20) if m.group(2) == "M" else (1 << 30)
    total = count * scale
    if total <= 0 or total > MAX_MEM_LIMIT_BYTES:
        raise ValueError(f"memory limit out of range: {raw!r}")
    return f"{count}{m.group(2)}", total


def raise_oom_score_adj(target: int = 300) -> None:
    try:
        cur = int(Path("/proc/self/oom_score_adj").read_text().strip())
        if cur < target:
            Path("/proc/self/oom_score_adj").write_text(f"{target}\n")
    except (OSError, ValueError):
        pass


def read_unified_cgroup(pid: int | str = "self", *, proc_root: Path = Path("/proc")) -> str:
    raw = _read_bounded(proc_root / str(pid) / "cgroup", limit=16384)
    if not raw:
        raise RuntimeError(f"cannot read /proc/{pid}/cgroup")
    lines = [line for line in raw.decode("utf-8", errors="replace").splitlines() if line]
    if len(lines) != 1 or not lines[0].startswith("0::"):
        raise RuntimeError("unified cgroup v2 hierarchy is required for --memory-max")
    rel = lines[0][3:].strip()
    if not rel.startswith("/") or ".." in Path(rel).parts:
        raise RuntimeError(f"invalid unified cgroup path: {rel!r}")
    return rel


def verify_scope_limits(
    unit: str,
    want_max: int,
    want_swap: int | None,
    *,
    proc_root: Path = Path("/proc"),
    cgroup_root: Path = Path("/sys/fs/cgroup"),
) -> tuple[str, int, int | None]:
    rel = read_unified_cgroup("self", proc_root=proc_root)
    if Path(rel).name != unit:
        raise RuntimeError(f"process is not inside expected scope {unit} (got {rel})")
    cg_dir = cgroup_root / rel.lstrip("/")
    if not cg_dir.is_dir():
        raise RuntimeError(f"scope cgroup directory missing: {cg_dir}")
    try:
        raw_max = (cg_dir / "memory.max").read_text().strip()
    except OSError as error:
        raise RuntimeError(f"cannot read scope memory.max: {error}") from error
    if not raw_max.isdigit() or int(raw_max) > want_max:
        raise RuntimeError(f"scope memory.max not enforced (expected <={want_max}, got {raw_max!r})")
    eff_max = int(raw_max)
    eff_swap: int | None = None
    if want_swap is not None:
        try:
            raw_swap = (cg_dir / "memory.swap.max").read_text().strip()
        except OSError as error:
            raise RuntimeError(f"cannot read scope memory.swap.max: {error}") from error
        if not raw_swap.isdigit() or int(raw_swap) > want_swap:
            raise RuntimeError(
                f"scope memory.swap.max not enforced (expected <={want_swap}, got {raw_swap!r})"
            )
        eff_swap = int(raw_swap)
    return rel, eff_max, eff_swap


def join_verified_scope(
    expected_scope: str,
    peer_pid: int,
    pin: PinnedSocket,
    *,
    proc_root: Path = Path("/proc"),
    cgroup_root: Path = Path("/sys/fs/cgroup"),
) -> None:
    uid = os.getuid()
    if peer_pid <= 0:
        raise RuntimeError("cannot verify scope peer PID")
    try:
        peer_st = os.stat(proc_root / str(peer_pid))
    except OSError as error:
        raise RuntimeError(f"private desktop peer exited before scope join: {error}") from error
    if peer_st.st_uid != uid:
        raise RuntimeError("private desktop peer UID mismatch")

    peer_rel = read_unified_cgroup(peer_pid, proc_root=proc_root)
    if Path(peer_rel).name != expected_scope:
        raise RuntimeError(f"private desktop peer is not in expected scope {expected_scope}")
    cg_dir = cgroup_root / peer_rel.lstrip("/")
    procs_file = cg_dir / "cgroup.procs"
    if not cg_dir.is_dir() or not procs_file.is_file():
        raise RuntimeError(f"delegated scope cgroup unavailable at {cg_dir}")

    pin.require_match()
    self_rel = read_unified_cgroup("self", proc_root=proc_root)
    if self_rel != peer_rel:
        try:
            fd = os.open(procs_file, os.O_WRONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
            try:
                os.write(fd, f"{os.getpid()}\n".encode("ascii"))
            finally:
                os.close(fd)
        except OSError as error:
            raise RuntimeError(
                f"cannot join private desktop memory scope {expected_scope} ({error}); "
                "run from the same user session or launch directly via private-desktop/start -- PROGRAM"
            ) from error
        joined_rel = read_unified_cgroup("self", proc_root=proc_root)
        if joined_rel != peer_rel:
            raise RuntimeError(f"scope migration into {expected_scope} was not applied")
    raise_oom_score_adj(300)


class ManagedGroup:
    """Process-group leader observed with waitid(WNOWAIT) so its PGID stays
    pinned in the kernel process table until group signaling completes."""

    def __init__(self, proc: subprocess.Popen) -> None:
        self.proc = proc
        self.reaped_code: int | None = None

    @property
    def pid(self) -> int:
        return self.proc.pid

    def exited_status(self) -> int | None:
        if self.reaped_code is not None:
            return self.reaped_code
        try:
            res = os.waitid(os.P_PID, self.proc.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            rc = self.proc.poll()
            self.reaped_code = 0 if rc is None else (rc if rc >= 0 else 128 - rc)
            return self.reaped_code
        if res is None:
            return None
        if res.si_code == os.CLD_EXITED:
            return res.si_status
        return 128 + res.si_status

    def reap(self, timeout: float = 1.0) -> int | None:
        if self.reaped_code is not None:
            return self.reaped_code
        try:
            rc = self.proc.wait(timeout=max(0.05, timeout))
        except subprocess.TimeoutExpired:
            return None
        self.reaped_code = rc if rc >= 0 else 128 - rc
        return self.reaped_code


def stop_managed_groups(
    groups: list[ManagedGroup],
    *,
    grace_s: float = 1.0,
    deadline: float | None = None,
) -> bool:
    pending = [g for g in groups if g.reaped_code is None]
    if not pending:
        return True
    now = time.monotonic()
    hard_deadline = (now + 5.0) if deadline is None else deadline
    term_deadline = min(now + grace_s, hard_deadline)

    for g in pending:
        try:
            os.killpg(g.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass

    while time.monotonic() < term_deadline:
        if all(g.exited_status() is not None for g in pending):
            break
        time.sleep(0.02)

    # Always issue SIGKILL to still-running leaders (and catch sub-members of exited leaders
    # while the zombie leader still pins the PGID) before reaping.
    for g in pending:
        if g.reaped_code is None:
            if g.exited_status() is None:
                try:
                    os.killpg(g.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            else:
                try:
                    os.killpg(g.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    all_reaped = True
    for g in pending:
        left = max(0.05, hard_deadline - time.monotonic())
        if g.reap(timeout=left) is None:
            all_reaped = False
            print(f"private desktop: timed out reaping child group {g.pid}", file=sys.stderr)
    return all_reaped


def parse_stat_starttime(stat_bytes: bytes) -> bytes | None:
    idx = stat_bytes.rfind(b")")
    if idx < 0:
        return None
    fields = stat_bytes[idx + 1 :].split()
    if len(fields) <= 19:
        return None
    ticks = fields[19]
    return ticks if ticks.isdigit() else None


def _read_bounded(path: Path, limit: int = 262144) -> bytes | None:
    try:
        fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC)
    except OSError:
        return None
    try:
        chunks = bytearray()
        while len(chunks) <= limit:
            part = os.read(fd, min(65536, limit + 1 - len(chunks)))
            if not part:
                return bytes(chunks)
            chunks.extend(part)
        return None
    except OSError:
        return None
    finally:
        os.close(fd)


def match_session_orphan(
    pid: int,
    *,
    uid: int,
    want_id: bytes,
    want_rt: bytes,
    proc_root: Path = Path("/proc"),
) -> bytes | None:
    pdir = proc_root / str(pid)
    try:
        st = os.stat(pdir)
    except OSError:
        return None
    if st.st_uid != uid:
        return None
    raw_env = _read_bounded(pdir / "environ")
    if not raw_env:
        return None
    entries = set(raw_env.split(b"\0"))
    if want_id not in entries or want_rt not in entries:
        return None
    raw_stat = _read_bounded(pdir / "stat", limit=16384)
    if not raw_stat:
        return None
    return parse_stat_starttime(raw_stat)


def scan_session_orphans(
    app_id: str,
    runtime: Path,
    *,
    uid: int | None = None,
    exclude_pids: set[int] | None = None,
    proc_root: Path = Path("/proc"),
) -> dict[int, bytes]:
    my_uid = os.getuid() if uid is None else uid
    skip = {os.getpid()} | (exclude_pids or set())
    want_id = f"KMSCUA_APP_ID={app_id}".encode()
    want_rt = b"XDG_RUNTIME_DIR=" + os.fsencode(runtime)
    found: dict[int, bytes] = {}
    try:
        names = os.listdir(proc_root)
    except OSError:
        return found
    for entry in names:
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid in skip:
            continue
        ticks = match_session_orphan(
            pid, uid=my_uid, want_id=want_id, want_rt=want_rt, proc_root=proc_root
        )
        if ticks is not None:
            found[pid] = ticks
    return found


_DEFAULT_FN = object()


def signal_verified_orphan(
    pid: int,
    ticks: bytes,
    sig: int,
    *,
    app_id: str,
    runtime: Path,
    uid: int | None = None,
    proc_root: Path = Path("/proc"),
    pidfd_open=_DEFAULT_FN,
    pidfd_send=_DEFAULT_FN,
) -> bool:
    open_fn = getattr(os, "pidfd_open", None) if pidfd_open is _DEFAULT_FN else pidfd_open
    send_fn = getattr(signal, "pidfd_send_signal", None) if pidfd_send is _DEFAULT_FN else pidfd_send
    if open_fn is None or send_fn is None:
        raise OSError(errno.ENOSYS, "pidfd unavailable")
    my_uid = os.getuid() if uid is None else uid
    want_id = f"KMSCUA_APP_ID={app_id}".encode()
    want_rt = b"XDG_RUNTIME_DIR=" + os.fsencode(runtime)
    try:
        fd = open_fn(pid, 0)
    except ProcessLookupError:
        return False
    except OSError as error:
        if error.errno in (errno.ESRCH, errno.ENOENT):
            return False
        if error.errno in (errno.ENOSYS, errno.EPERM, errno.EACCES):
            raise
        return False
    try:
        cur_ticks = match_session_orphan(
            pid, uid=my_uid, want_id=want_id, want_rt=want_rt, proc_root=proc_root
        )
        if cur_ticks != ticks:
            return False
        try:
            send_fn(fd, sig)
            return True
        except ProcessLookupError:
            return False
        except OSError as error:
            if error.errno == errno.ESRCH:
                return False
            if error.errno in (errno.ENOSYS, errno.EPERM, errno.EACCES):
                raise
            return False
    finally:
        os.close(fd)


def sweep_session_orphans(
    app_id: str,
    runtime: Path,
    *,
    exclude_pids: set[int] | None = None,
    grace_s: float = 1.0,
    deadline: float | None = None,
    proc_root: Path = Path("/proc"),
    pidfd_open=_DEFAULT_FN,
    pidfd_send=_DEFAULT_FN,
) -> bool:
    open_fn = getattr(os, "pidfd_open", None) if pidfd_open is _DEFAULT_FN else pidfd_open
    send_fn = getattr(signal, "pidfd_send_signal", None) if pidfd_send is _DEFAULT_FN else pidfd_send
    if open_fn is None or send_fn is None:
        print("private desktop: pidfd unavailable; skipping detached orphan sweep", file=sys.stderr)
        return True

    now = time.monotonic()
    hard_deadline = (now + 3.0) if deadline is None else deadline
    term_deadline = min(now + grace_s, hard_deadline)
    warned_blocked = False
    termed: dict[int, bytes] = {}

    while True:
        procs = scan_session_orphans(
            app_id, runtime, exclude_pids=exclude_pids, proc_root=proc_root
        )
        if not procs:
            return True
        for pid, ticks in procs.items():
            if termed.get(pid) == ticks:
                continue
            try:
                signal_verified_orphan(
                    pid,
                    ticks,
                    signal.SIGTERM,
                    app_id=app_id,
                    runtime=runtime,
                    proc_root=proc_root,
                    pidfd_open=open_fn,
                    pidfd_send=send_fn,
                )
                termed[pid] = ticks
            except OSError as error:
                if error.errno == errno.ENOSYS:
                    print(
                        "private desktop: pidfd blocked by kernel/sandbox; skipping detached orphan sweep",
                        file=sys.stderr,
                    )
                    return True
                if not warned_blocked:
                    warned_blocked = True
                    print(f"private desktop: pidfd signal warning: {error}", file=sys.stderr)
        if time.monotonic() >= term_deadline:
            break
        time.sleep(min(0.1, max(0.01, term_deadline - time.monotonic())))

    for attempt in range(2):
        if time.monotonic() >= hard_deadline:
            break
        procs = scan_session_orphans(
            app_id, runtime, exclude_pids=exclude_pids, proc_root=proc_root
        )
        if not procs:
            return True
        for pid, ticks in procs.items():
            try:
                signal_verified_orphan(
                    pid,
                    ticks,
                    signal.SIGKILL,
                    app_id=app_id,
                    runtime=runtime,
                    proc_root=proc_root,
                    pidfd_open=open_fn,
                    pidfd_send=send_fn,
                )
            except OSError:
                pass
        if attempt == 0 and time.monotonic() + 0.1 < hard_deadline:
            time.sleep(0.1)

    remaining = scan_session_orphans(
        app_id, runtime, exclude_pids=exclude_pids, proc_root=proc_root
    )
    if remaining:
        print(
            f"private desktop: {len(remaining)} detached process(es) survived teardown",
            file=sys.stderr,
        )
        return False
    return True

