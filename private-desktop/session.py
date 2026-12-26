import fcntl
import os
import re
import shutil
import socket
import stat
import struct
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

MAX_UNIX_PATH = 107
MAX_XDG_RUNTIME_BASE = MAX_UNIX_PATH - len("/cua-12345678/sway-ipc.4294967295.4194304.sock")
SAFE_PATH_RE = re.compile(r"^[A-Za-z0-9_./-]+$")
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
