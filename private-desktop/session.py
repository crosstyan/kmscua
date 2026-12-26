import errno
import fcntl
import json
import os
import re
import secrets
import select
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
import types
from dataclasses import dataclass
from pathlib import Path

MAX_UNIX_PATH = 107
MAX_APP_ENV_BYTES = 4096
MAX_XDG_RUNTIME_BASE = MAX_UNIX_PATH - len("/cua-12345678/sway-ipc.4294967295.4194304.sock")
SAFE_PATH_RE = re.compile(r"^[A-Za-z0-9_./-]+$")
APP_ID_RE = re.compile(r"^[0-9a-f]{32}$")
SCOPE_TOKEN_RE = re.compile(r"^[0-9a-f]{16}$")
DISPLAY_RE = re.compile(r"^:[0-9]+$")
MEM_SIZE_RE = re.compile(r"^([1-9][0-9]*)([MG])$")
MAX_MEM_LIMIT_BYTES = 1024 << 30
O_PATH = getattr(os, "O_PATH", 0o10000000)
PEERCRED_STRUCT = struct.Struct("3i")
SWAY_IPC_HEADER = struct.Struct("=6sII")

VALID_SWAY_NODE_TYPES = frozenset(
    {"root", "output", "workspace", "con", "floating_con", "dockarea"}
)
REQUIRED_APP_ENV_KEYS = frozenset(
    {"v", "id", "runtime", "home", "wayland", "sway", "dbus", "display", "scope"}
)

GUEST_BASE_ENV = ("PATH", "USER", "LANG", "LC_ALL", "TZ")


def _log_stderr(msg: str) -> None:
    try:
        print(msg, file=sys.stderr)
    except OSError:
        pass


def ensure_default_sigchld() -> None:
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)


def load_private_helper_module(helper_dir_raw: str | Path, mod_name: str):
    """Load an exact private-desktop helper `.py` file by `O_NOFOLLOW` descriptor and
    `compile()`/`exec()` without adding `helper_dir` to `sys.path`, ignoring `__pycache__`,
    shadow packages, and compiled `.so` extensions."""
    if not re.fullmatch(r"[a-z_][a-z0-9_]*", mod_name):
        raise ValueError(f"invalid private helper module name: {mod_name!r}")
    uid = os.getuid()
    helper_dir = os.path.realpath(os.fspath(helper_dir_raw))
    if not helper_dir.startswith("/"):
        raise RuntimeError(f"untrusted relative helper directory: {helper_dir}")
    rst = os.lstat("/")
    if (
        not stat.S_ISDIR(rst.st_mode)
        or rst.st_uid not in (0, uid)
        or ((rst.st_mode & 0o022) and not (rst.st_mode & stat.S_ISVTX))
    ):
        raise RuntimeError("untrusted root directory permissions")
    cur = "/"
    parts = [p for p in helper_dir.split("/") if p]
    hst = rst
    for idx, part in enumerate(parts):
        cur = os.path.join(cur, part)
        cst = os.lstat(cur)
        if stat.S_ISLNK(cst.st_mode) or not stat.S_ISDIR(cst.st_mode) or cst.st_uid not in (0, uid):
            raise RuntimeError(f"untrusted helper ancestor directory: {cur}")
        if idx == len(parts) - 1:
            if (cst.st_mode & 0o022) != 0:
                raise RuntimeError(f"writable helper directory refused: {cur}")
            hst = cst
        elif (cst.st_mode & 0o022) and not (cst.st_mode & stat.S_ISVTX):
            raise RuntimeError(f"writable non-sticky helper ancestor refused: {cur}")
    require_root = hst.st_uid == 0 and uid != 0
    mod_path = os.path.join(helper_dir, f"{mod_name}.py")
    fd = os.open(mod_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        mst = os.fstat(fd)
        if not stat.S_ISREG(mst.st_mode) or (mst.st_mode & 0o022) != 0:
            raise RuntimeError(f"untrusted or writable helper module: {mod_path}")
        if require_root:
            if mst.st_uid != 0:
                raise RuntimeError(f"root-owned helper tree requires root-owned module: {mod_path}")
        elif mst.st_uid not in (0, uid):
            raise RuntimeError(f"untrusted owner on helper module: {mod_path}")
        chunks = bytearray()
        max_bytes = 2 << 20
        while len(chunks) <= max_bytes:
            part_b = os.read(fd, min(65536, max_bytes + 1 - len(chunks)))
            if not part_b:
                break
            chunks.extend(part_b)
        if len(chunks) > max_bytes:
            raise RuntimeError(f"oversized helper module: {mod_path}")
    finally:
        os.close(fd)
    code = compile(bytes(chunks), mod_path, "exec", dont_inherit=True)
    mod = types.ModuleType(mod_name)
    mod.__file__ = mod_path
    mod.__package__ = ""
    prev = sys.modules.get(mod_name)
    sys.modules[mod_name] = mod
    try:
        exec(code, mod.__dict__)
    except BaseException:
        if prev is None:
            sys.modules.pop(mod_name, None)
        else:
            sys.modules[mod_name] = prev
        raise
    return mod


def connect_unix_interruptible(
    path_str: str,
    *,
    deadline: float,
    stop_fd: int = -1,
    stop_check=None,
    cancel_msg: str = "socket connect cancelled: private desktop stopping",
    timeout_msg: str = "Unix socket connect timed out",
) -> socket.socket:
    """Connect a non-blocking `AF_UNIX` stream socket with latch wakeup and `EAGAIN`
    full-backlog retries (opening a fresh socket on `EAGAIN`/`EWOULDBLOCK` rather than
    treating an unconnected socket as writable-complete)."""
    while True:
        if stop_check is not None and stop_check():
            raise RuntimeError(cancel_msg)
        left = deadline - time.monotonic()
        if left <= 0:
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
                    while True:
                        if stop_check is not None and stop_check():
                            raise RuntimeError(cancel_msg) from None
                        rem = deadline - time.monotonic()
                        if rem <= 0:
                            raise TimeoutError(timeout_msg) from None
                        rlist = [stop_fd] if stop_fd >= 0 else []
                        readable, writable, _ = select.select(rlist, [sock], [], rem)
                        if readable and stop_check is not None and stop_check():
                            raise RuntimeError(cancel_msg) from None
                        if sock in writable:
                            so_err = sock.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR)
                            if so_err != 0:
                                raise OSError(so_err, os.strerror(so_err)) from None
                            return sock
                if err.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                    sock.close()
                    rem = deadline - time.monotonic()
                    if rem <= 0:
                        raise TimeoutError(timeout_msg) from None
                    slice_s = min(0.02, rem)
                    if stop_fd >= 0:
                        readable, _, _ = select.select([stop_fd], [], [], slice_s)
                        if readable and stop_check is not None and stop_check():
                            raise RuntimeError(cancel_msg) from None
                    else:
                        time.sleep(slice_s)
                    continue
                raise
        except BaseException:
            sock.close()
            raise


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


def validate_ancestors(
    path: Path,
    uid: int,
    *,
    allow_missing_leaf: bool = False,
    check_leaf_perms: bool = False,
) -> None:
    if not path.is_absolute():
        raise ValueError(f"expected an absolute path: {path}")
    root_st = os.lstat(Path("/"))
    if stat.S_ISLNK(root_st.st_mode) or not stat.S_ISDIR(root_st.st_mode):
        raise ValueError("filesystem root is not a directory")
    if root_st.st_uid not in (0, uid) or (
        (root_st.st_mode & 0o022) and not (root_st.st_mode & stat.S_ISVTX)
    ):
        raise ValueError("untrusted or writable non-sticky filesystem root")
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
        if not is_leaf or check_leaf_perms:
            if st.st_uid not in (0, uid):
                raise ValueError(f"untrusted ancestor owner on {current}")
            if (st.st_mode & 0o022) and not (st.st_mode & stat.S_ISVTX):
                raise ValueError(f"writable non-sticky ancestor refused: {current}")


def _rmtree_fd(dir_fd: int) -> None:
    """Recursively remove all contents inside an open directory FD without following symlinks."""
    try:
        os.fchmod(dir_fd, 0o700)
    except OSError:
        pass
    dup_fd = os.dup(dir_fd)
    try:
        with os.scandir(dup_fd) as it:
            names = [entry.name for entry in it]
    finally:
        os.close(dup_fd)
    for name in names:
        try:
            st = os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
        except FileNotFoundError:
            continue
        if stat.S_ISDIR(st.st_mode):
            child_fd = os.open(
                name,
                os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
                dir_fd=dir_fd,
            )
            try:
                _rmtree_fd(child_fd)
            finally:
                os.close(child_fd)
            try:
                os.rmdir(name, dir_fd=dir_fd)
            except FileNotFoundError:
                pass
        else:
            try:
                os.unlink(name, dir_fd=dir_fd)
            except FileNotFoundError:
                pass


def _rmdir_if_same_leaf(path: Path, dev: int, ino: int, *, label: str = "directory") -> bool:
    """Remove empty leaf directory `path` only if its parent entry still names `(dev, ino)`.
    Confirmed absence returns True; expected replacement or non-empty directory returns False;
    genuine filesystem I/O or permission errors propagate as `OSError`."""
    uid = os.getuid()
    try:
        validate_ancestors(path, uid, allow_missing_leaf=True)
    except FileNotFoundError:
        return True
    except ValueError:
        _log_stderr(f"private desktop: leaving replaced {label} ancestor untouched: {path}")
        return False
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ENOTDIR):
            return True
        raise

    try:
        parent_fd = os.open(
            path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
        )
    except FileNotFoundError:
        return True
    except OSError as err:
        if err.errno == errno.ENOENT:
            return True
        if err.errno in (errno.ELOOP, errno.ENOTDIR):
            _log_stderr(f"private desktop: leaving replaced {label} parent untouched: {path}")
            return False
        raise

    try:
        try:
            st = os.stat(path.name, dir_fd=parent_fd, follow_symlinks=False)
        except FileNotFoundError:
            return True
        if not stat.S_ISDIR(st.st_mode) or (st.st_dev, st.st_ino) != (dev, ino):
            _log_stderr(f"private desktop: leaving replaced {label} untouched: {path}")
            return False
        try:
            os.rmdir(path.name, dir_fd=parent_fd)
            return True
        except FileNotFoundError:
            return True
        except OSError as err:
            if err.errno in (errno.ENOTEMPTY, errno.EEXIST):
                _log_stderr(f"private desktop: leaving non-empty {label} untouched: {path}")
                return False
            raise
    finally:
        os.close(parent_fd)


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
        except FileNotFoundError:
            return False
        except OSError as err:
            if err.errno in (errno.ENOENT, errno.ENOTDIR):
                return False
            raise
        return stat.S_ISDIR(st.st_mode) and (st.st_dev, st.st_ino) == (self.dev, self.ino)

    def close(self) -> None:
        if self.fd >= 0:
            fd, self.fd = self.fd, -1
            os.close(fd)

    def remove_tree_if_same(self, *, _before_walk=None) -> bool:
        try:
            if self.fd < 0:
                return True
            try:
                st = os.lstat(self.path)
            except FileNotFoundError:
                return True
            except OSError as err:
                if err.errno in (errno.ENOENT, errno.ENOTDIR):
                    return True
                raise
            if not stat.S_ISDIR(st.st_mode) or (st.st_dev, st.st_ino) != (self.dev, self.ino):
                _log_stderr(f"private desktop: leaving replaced runtime path untouched: {self.path}")
                return False
            if _before_walk is not None:
                _before_walk()
            _rmtree_fd(self.fd)
            return _rmdir_if_same_leaf(self.path, self.dev, self.ino, label="runtime path")
        finally:
            self.close()

    def remove_empty_if_created(self) -> bool:
        try:
            if self.created and self.locked and self.fd >= 0:
                return _rmdir_if_same_leaf(
                    self.path, self.dev, self.ino, label="session directory"
                )
            return True
        finally:
            self.close()


def _rollback_fresh_empty_dir_by_parent(
    parent_fd: int,
    leaf_name: str,
    created_id: tuple[int, int] | None,
    uid: int,
    full_path: Path,
) -> bool:
    if parent_fd < 0 or created_id is None:
        _log_stderr(f"private desktop: preserving ambiguous directory after error: {full_path}")
        return False
    try:
        cur = os.stat(leaf_name, dir_fd=parent_fd, follow_symlinks=False)
    except FileNotFoundError:
        return True
    except OSError as err:
        _log_stderr(f"private desktop: cannot inspect {full_path} during rollback: {err}")
        return False
    if (
        not stat.S_ISDIR(cur.st_mode)
        or cur.st_uid != uid
        or (cur.st_dev, cur.st_ino) != created_id
    ):
        _log_stderr(f"private desktop: leaving replaced directory untouched: {full_path}")
        return False
    try:
        os.rmdir(leaf_name, dir_fd=parent_fd)
        return True
    except FileNotFoundError:
        return True
    except OSError as err:
        _log_stderr(f"private desktop: failed to remove partial directory {full_path}: {err}")
        return False


def open_session_dir(
    raw_path: Path,
    *,
    create: bool = False,
    lock: bool = False,
    check_sockets: bool = True,
    _before_lock=None,
) -> OwnedDir:
    if create and not lock:
        raise ValueError("create=True requires lock=True")
    uid = os.getuid()
    if create or lock:
        os.umask(0o077)
    path = normalize_no_resolve(raw_path)
    if path == Path("/"):
        raise ValueError("session directory cannot be filesystem root")
    if check_sockets:
        check_unix_path(path / "control.sock")
        check_unix_path(path / "preview.sock")
    validate_ancestors(path, uid, allow_missing_leaf=create)
    parent_fd = os.open(
        path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
    )
    created = False
    created_id: tuple[int, int] | None = None
    fd = -1
    have_lock = False
    lock_contended = False
    try:
        if create:
            try:
                os.mkdir(path.name, 0o700, dir_fd=parent_fd)
                created = True
                cst = os.stat(path.name, dir_fd=parent_fd, follow_symlinks=False)
                if stat.S_ISDIR(cst.st_mode) and cst.st_uid == uid:
                    created_id = (cst.st_dev, cst.st_ino)
            except FileExistsError:
                created = False
        try:
            fd = os.open(
                path.name,
                os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
                dir_fd=parent_fd,
            )
        except OSError as error:
            raise ValueError(f"cannot open session directory {path}: {error}") from error
        st = os.fstat(fd)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid or (st.st_mode & 0o077):
            raise ValueError("session directory must be owned by you with mode 0700")
        if created and created_id is not None and (st.st_dev, st.st_ino) != created_id:
            raise ValueError("session directory changed during open")
        if _before_lock is not None:
            _before_lock()
        if lock:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                have_lock = True
            except BlockingIOError as error:
                lock_contended = True
                raise RuntimeError(f"session directory already in use: {path}") from error
        lst = os.stat(path.name, dir_fd=parent_fd, follow_symlinks=False)
        if (lst.st_dev, lst.st_ino) != (st.st_dev, st.st_ino):
            raise ValueError("session directory changed during open")
        return OwnedDir(
            path=path,
            fd=fd,
            dev=st.st_dev,
            ino=st.st_ino,
            created=created and have_lock,
            locked=have_lock,
        )
    except BaseException:
        # Never remove a directory when another process won the flock race (`lock_contended`).
        # For non-contended early failures after `mkdir` (such as `EMFILE` on `os.open`), remove
        # only the matching empty leaf via pinned `parent_fd`.
        if created and not lock_contended:
            _rollback_fresh_empty_dir_by_parent(
                parent_fd, path.name, created_id, uid, path
            )
        if fd >= 0:
            os.close(fd)
        raise
    finally:
        os.close(parent_fd)


def _allocate_locked_tempdir(base: Path, prefix: str) -> OwnedDir:
    uid = os.getuid()
    os.umask(0o077)
    validate_ancestors(base, uid, allow_missing_leaf=False, check_leaf_perms=True)
    base_fd = os.open(base, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        base_st = os.fstat(base_fd)
        if (
            not stat.S_ISDIR(base_st.st_mode)
            or base_st.st_uid not in (0, uid)
            or ((base_st.st_mode & 0o022) and not (base_st.st_mode & stat.S_ISVTX))
        ):
            raise ValueError(f"untrusted or writable non-sticky allocation base: {base}")
        for _ in range(32):
            leaf_name = f"{prefix}{secrets.token_hex(8)}"
            created_path = base / leaf_name
            text = str(created_path)
            if not SAFE_PATH_RE.fullmatch(text) or ".." in created_path.parts:
                raise ValueError(f"unsafe generated runtime path: {created_path}")
            try:
                os.mkdir(leaf_name, 0o700, dir_fd=base_fd)
            except FileExistsError:
                continue
            created_id: tuple[int, int] | None = None
            fd = -1
            have_lock = False
            lock_contended = False
            try:
                cst = os.stat(leaf_name, dir_fd=base_fd, follow_symlinks=False)
                if stat.S_ISDIR(cst.st_mode) and cst.st_uid == uid:
                    created_id = (cst.st_dev, cst.st_ino)
                fd = os.open(
                    leaf_name,
                    os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
                    dir_fd=base_fd,
                )
                st_pre = os.fstat(fd)
                if (
                    created_id is None
                    or (st_pre.st_dev, st_pre.st_ino) != created_id
                    or not stat.S_ISDIR(st_pre.st_mode)
                    or st_pre.st_uid != uid
                ):
                    raise RuntimeError(
                        f"generated directory has unexpected identity/ownership: {created_path}"
                    )
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    have_lock = True
                except OSError as err:
                    if isinstance(err, BlockingIOError) or err.errno in (
                        errno.EAGAIN,
                        errno.EWOULDBLOCK,
                        errno.EACCES,
                    ):
                        lock_contended = True
                    raise
                os.fchmod(fd, 0o700)
                st = os.fstat(fd)
                if (
                    (st.st_dev, st.st_ino) != created_id
                    or not stat.S_ISDIR(st.st_mode)
                    or st.st_uid != uid
                    or (st.st_mode & 0o077)
                ):
                    raise RuntimeError(
                        f"generated directory has unexpected ownership/mode: {created_path}"
                    )
                lst = os.stat(leaf_name, dir_fd=base_fd, follow_symlinks=False)
                if (lst.st_dev, lst.st_ino) != (st.st_dev, st.st_ino):
                    raise RuntimeError(f"generated directory changed during open: {created_path}")
                ret_fd, fd = fd, -1
                return OwnedDir(
                    path=created_path,
                    fd=ret_fd,
                    dev=st.st_dev,
                    ino=st.st_ino,
                    created=True,
                    locked=True,
                )
            except BaseException:
                if not lock_contended:
                    _rollback_fresh_empty_dir_by_parent(
                        base_fd, leaf_name, created_id, uid, created_path
                    )
                raise
            finally:
                if fd >= 0:
                    os.close(fd)
        raise RuntimeError(f"unable to allocate unique directory under {base}")
    finally:
        os.close(base_fd)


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
        validate_ancestors(base, uid, allow_missing_leaf=False, check_leaf_perms=True)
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


def allocate_lazy_session_dir() -> OwnedDir:
    """Allocate a fresh, exclusive, flock-locked mode-0700 session directory whose
    control.sock and preview.sock paths both fit within the 107-byte AF_UNIX limit."""
    uid = os.getuid()
    os.umask(0o077)
    bases: list[Path] = []
    xdg_base = _usable_xdg_runtime_base()
    if xdg_base is not None:
        sample = xdg_base / f"cua-s-{'0' * 16}"
        if (
            len(os.fsencode(sample / "control.sock")) <= MAX_UNIX_PATH
            and len(os.fsencode(sample / "preview.sock")) <= MAX_UNIX_PATH
        ):
            bases.append(xdg_base)
    bases.append(Path("/tmp"))

    last_error: BaseException | None = None
    for base in bases:
        base_fd = -1
        try:
            validate_ancestors(base, uid, allow_missing_leaf=False, check_leaf_perms=True)
            base_fd = os.open(base, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
            base_st = os.fstat(base_fd)
            if (
                not stat.S_ISDIR(base_st.st_mode)
                or base_st.st_uid not in (0, uid)
                or ((base_st.st_mode & 0o022) and not (base_st.st_mode & stat.S_ISVTX))
            ):
                raise ValueError(f"untrusted or writable non-sticky session base: {base}")
        except (OSError, ValueError) as err:
            if base_fd >= 0:
                os.close(base_fd)
            last_error = err
            continue
        try:
            for _ in range(32):
                leaf_name = f"cua-s-{secrets.token_hex(8)}"
                candidate = base / leaf_name
                text = str(candidate)
                if not SAFE_PATH_RE.fullmatch(text) or ".." in candidate.parts:
                    raise ValueError(f"unsafe generated session path: {candidate}")
                check_unix_path(candidate / "control.sock")
                check_unix_path(candidate / "preview.sock")
                try:
                    os.mkdir(leaf_name, 0o700, dir_fd=base_fd)
                except FileExistsError:
                    continue
                except OSError as err:
                    last_error = err
                    break
                created_id: tuple[int, int] | None = None
                fd = -1
                have_lock = False
                lock_contended = False
                try:
                    cst = os.stat(leaf_name, dir_fd=base_fd, follow_symlinks=False)
                    if stat.S_ISDIR(cst.st_mode) and cst.st_uid == uid:
                        created_id = (cst.st_dev, cst.st_ino)
                    fd = os.open(
                        leaf_name,
                        os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC,
                        dir_fd=base_fd,
                    )
                    st_pre = os.fstat(fd)
                    if (
                        created_id is None
                        or (st_pre.st_dev, st_pre.st_ino) != created_id
                        or not stat.S_ISDIR(st_pre.st_mode)
                        or st_pre.st_uid != uid
                    ):
                        raise RuntimeError(
                            f"generated session directory has unexpected identity: {candidate}"
                        )
                    try:
                        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        have_lock = True
                    except OSError as err:
                        if isinstance(err, BlockingIOError) or err.errno in (
                            errno.EAGAIN,
                            errno.EWOULDBLOCK,
                            errno.EACCES,
                        ):
                            lock_contended = True
                        raise
                    os.fchmod(fd, 0o700)
                    st = os.fstat(fd)
                    if (
                        (st.st_dev, st.st_ino) != created_id
                        or not stat.S_ISDIR(st.st_mode)
                        or st.st_uid != uid
                        or (st.st_mode & 0o077)
                    ):
                        raise RuntimeError(
                            f"generated session directory has unexpected mode: {candidate}"
                        )
                    lst = os.stat(leaf_name, dir_fd=base_fd, follow_symlinks=False)
                    if (lst.st_dev, lst.st_ino) != (st.st_dev, st.st_ino):
                        raise RuntimeError(
                            f"generated session directory changed during open: {candidate}"
                        )
                    ret_fd, fd = fd, -1
                    return OwnedDir(
                        path=candidate,
                        fd=ret_fd,
                        dev=st.st_dev,
                        ino=st.st_ino,
                        created=True,
                        locked=True,
                    )
                except BaseException:
                    if not lock_contended:
                        _rollback_fresh_empty_dir_by_parent(
                            base_fd, leaf_name, created_id, uid, candidate
                        )
                    raise
                finally:
                    if fd >= 0:
                        os.close(fd)
        finally:
            os.close(base_fd)
    raise RuntimeError(f"unable to allocate lazy private session directory: {last_error}")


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

    def unlink_if_same(self) -> bool:
        try:
            if self.owner_dir.fd < 0:
                return True
            try:
                cur = os.stat(self.name, dir_fd=self.owner_dir.fd, follow_symlinks=False)
            except FileNotFoundError:
                return True
            if (cur.st_dev, cur.st_ino) == (self.dev, self.ino):
                try:
                    os.unlink(self.name, dir_fd=self.owner_dir.fd)
                except FileNotFoundError:
                    pass
                return True
            _log_stderr(f"private desktop: leaving replaced socket untouched: {self.path}")
            return False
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


def bind_pinned_socket(owner_dir: OwnedDir, name: str) -> tuple[socket.socket, PinnedSocket]:
    uid = os.getuid()
    full_path = owner_dir.path / name
    check_unix_path(full_path)
    try:
        os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
    except FileNotFoundError:
        pass
    else:
        raise RuntimeError(
            f"refusing existing entry at {full_path}; choose a fresh session directory"
        )
    listener = socket.socket(socket.AF_UNIX)
    keep_listener = False
    bound = False
    pin_fd = -1
    bound_id: tuple[int, int] | None = None
    try:
        try:
            listener.bind(str(full_path))
            bound = True
        except OSError as error:
            if error.errno == errno.EADDRINUSE:
                raise RuntimeError(
                    f"refusing existing entry at {full_path}; choose a fresh session directory"
                ) from error
            raise
        pin_fd = os.open(name, O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=owner_dir.fd)
        st = os.fstat(pin_fd)
        if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid:
            raise RuntimeError(f"bound entry is not an owned Unix socket: {full_path}")
        bound_id = (st.st_dev, st.st_ino)
        cur_before = os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
        if (cur_before.st_dev, cur_before.st_ino) != bound_id:
            raise RuntimeError(f"bound socket changed before chmod: {full_path}")
        os.chmod(name, 0o600, dir_fd=owner_dir.fd, follow_symlinks=False)
        cur_after = os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
        if (
            not stat.S_ISSOCK(cur_after.st_mode)
            or cur_after.st_uid != uid
            or (cur_after.st_dev, cur_after.st_ino) != bound_id
        ):
            raise RuntimeError(f"bound socket replaced during chmod: {full_path}")
        ret_fd, pin_fd = pin_fd, -1
        keep_listener = True
        return listener, PinnedSocket(
            owner_dir=owner_dir,
            name=name,
            fd=ret_fd,
            dev=bound_id[0],
            ino=bound_id[1],
            uid=uid,
        )
    except BaseException:
        # Hold `pin_fd` and `listener` open through rollback comparison & unlink so the kernel
        # cannot recycle `bound_id` before we unlink!
        if bound and owner_dir.fd >= 0:
            if bound_id is None:
                _log_stderr(
                    f"private desktop: preserving unpinned socket after bind error: {full_path}"
                )
            else:
                try:
                    cur = os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
                except FileNotFoundError:
                    cur = None
                except OSError as err:
                    cur = None
                    _log_stderr(
                        f"private desktop: cannot inspect socket {full_path} during rollback: {err}"
                    )
                if cur is not None:
                    if (
                        stat.S_ISSOCK(cur.st_mode)
                        and cur.st_uid == uid
                        and (cur.st_dev, cur.st_ino) == bound_id
                    ):
                        try:
                            os.unlink(name, dir_fd=owner_dir.fd)
                        except FileNotFoundError:
                            pass
                        except OSError as err:
                            _log_stderr(
                                f"private desktop: failed to unlink {full_path} during rollback: {err}"
                            )
                    else:
                        _log_stderr(
                            f"private desktop: leaving replaced socket untouched after bind error: {full_path}"
                        )
        raise
    finally:
        if pin_fd >= 0:
            os.close(pin_fd)
        if not keep_listener:
            listener.close()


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


def _sendall_until(
    sock: socket.socket,
    payload: bytes,
    deadline: float,
    *,
    stop_fd: int = -1,
    stop_check=None,
) -> None:
    view = memoryview(payload)
    sent = 0
    while sent < len(view):
        if stop_check is not None and stop_check():
            raise RuntimeError("Sway IPC cancelled: private desktop stopping")
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("Sway IPC write timed out")
        rlist = [stop_fd] if stop_fd >= 0 else []
        readable, writable, _ = select.select(rlist, [sock], [], left)
        if readable and stop_check is not None and stop_check():
            raise RuntimeError("Sway IPC cancelled: private desktop stopping")
        if not writable:
            if stop_check is not None and stop_check():
                raise RuntimeError("Sway IPC cancelled: private desktop stopping")
            raise TimeoutError("Sway IPC write timed out")
        try:
            n = sock.send(view[sent:])
        except BlockingIOError:
            continue
        if n <= 0:
            raise RuntimeError("Sway IPC socket closed during write")
        sent += n


def _recv_exact_until(
    sock: socket.socket,
    size: int,
    deadline: float,
    *,
    stop_fd: int = -1,
    stop_check=None,
) -> bytes:
    buf = bytearray()
    while len(buf) < size:
        if stop_check is not None and stop_check():
            raise RuntimeError("Sway IPC cancelled: private desktop stopping")
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("Sway IPC read timed out")
        rlist = [sock]
        if stop_fd >= 0:
            rlist.append(stop_fd)
        readable, _, _ = select.select(rlist, [], [], left)
        if stop_check is not None and stop_check():
            raise RuntimeError("Sway IPC cancelled: private desktop stopping")
        if sock not in readable:
            if not readable:
                raise TimeoutError("Sway IPC read timed out")
            continue
        try:
            chunk = sock.recv(min(65536, size - len(buf)))
        except BlockingIOError:
            continue
        if not chunk:
            raise RuntimeError("Sway IPC closed before full reply")
        buf.extend(chunk)
    return bytes(buf)


def query_sway(
    swaysock: str,
    kind: str,
    *,
    deadline: float | None = None,
    timeout: float = 2.0,
    stop_fd: int = -1,
    stop_check=None,
):
    opcode = {"get_outputs": 3, "get_tree": 4}[kind]
    eff_deadline = (time.monotonic() + timeout) if deadline is None else deadline
    if stop_check is not None and stop_check():
        raise RuntimeError("Sway IPC cancelled: private desktop stopping")
    ipc = connect_unix_interruptible(
        swaysock,
        deadline=eff_deadline,
        stop_fd=stop_fd,
        stop_check=stop_check,
        cancel_msg="Sway IPC cancelled: private desktop stopping",
        timeout_msg="Sway IPC connect timed out",
    )
    with ipc:
        _sendall_until(
            ipc,
            SWAY_IPC_HEADER.pack(b"i3-ipc", 0, opcode),
            eff_deadline,
            stop_fd=stop_fd,
            stop_check=stop_check,
        )
        raw_hdr = _recv_exact_until(
            ipc,
            SWAY_IPC_HEADER.size,
            eff_deadline,
            stop_fd=stop_fd,
            stop_check=stop_check,
        )
        magic, size, reply = SWAY_IPC_HEADER.unpack(raw_hdr)
        if magic != b"i3-ipc" or reply != opcode or size > (8 << 20):
            raise RuntimeError("invalid Sway reply")
        raw_body = _recv_exact_until(
            ipc,
            size,
            eff_deadline,
            stop_fd=stop_fd,
            stop_check=stop_check,
        )
        return json.loads(raw_body)


def check_geometry(
    swaysock: str,
    width: int,
    height: int,
    *,
    deadline: float | None = None,
    stop_fd: int = -1,
    stop_check=None,
) -> None:
    outputs = query_sway(
        swaysock,
        "get_outputs",
        deadline=deadline,
        stop_fd=stop_fd,
        stop_check=stop_check,
    )
    rect = {"x": 0, "y": 0, "width": width, "height": height}
    if (
        not isinstance(outputs, list)
        or len(outputs) != 1
        or not isinstance(outputs[0], dict)
        or outputs[0].get("name") != "HEADLESS-1"
        or not outputs[0].get("active", True)
        or outputs[0].get("rect") != rect
        or outputs[0].get("scale") != 1
        or outputs[0].get("transform") != "normal"
    ):
        raise RuntimeError("unexpected private output geometry")


def _validate_deps_subtree_entries(sub_path: Path, *, my_uid: int, require_root: bool) -> None:
    def _check_uid(st_obj: os.stat_result, p: Path) -> None:
        if require_root:
            if st_obj.st_uid != 0:
                raise ValueError(f"root-owned helper tree requires root-owned {p}")
        elif st_obj.st_uid not in (0, my_uid):
            raise ValueError(f"untrusted ownership on {p}")

    root_st = os.lstat(sub_path)
    visited_dirs: set[tuple[int, int]] = {(root_st.st_dev, root_st.st_ino)}
    stack = [sub_path]
    while stack:
        cur_dir = stack.pop()
        try:
            entries = list(os.scandir(cur_dir))
        except OSError as err:
            raise ValueError(f"cannot inspect {cur_dir}: {err}") from err
        for entry in entries:
            entry_path = Path(entry.path)
            try:
                est = os.lstat(entry_path)
            except OSError as err:
                raise ValueError(f"cannot stat {entry_path}: {err}") from err
            _check_uid(est, entry_path)
            if stat.S_ISLNK(est.st_mode):
                target = Path(os.path.realpath(entry_path))
                try:
                    tst = os.lstat(target)
                except FileNotFoundError as err:
                    raise ValueError(f"broken symlink in helper .deps tree: {entry_path}") from err
                except OSError as err:
                    raise ValueError(f"cannot inspect symlink target {target}: {err}") from err
                if stat.S_ISLNK(tst.st_mode) or not (
                    stat.S_ISREG(tst.st_mode) or stat.S_ISDIR(tst.st_mode)
                ):
                    raise ValueError(f"unsafe symlink target in helper .deps tree: {entry_path}")
                if target.parent != Path("/"):
                    validate_ancestors(
                        target.parent,
                        my_uid,
                        allow_missing_leaf=False,
                        check_leaf_perms=True,
                    )
                    pst_target = os.lstat(target.parent)
                    _check_uid(pst_target, target.parent)
                    if pst_target.st_mode & 0o022:
                        raise ValueError(
                            f"writable symlink target parent refused in .deps: {target.parent}"
                        )
                _check_uid(tst, target)
                if tst.st_mode & 0o022:
                    raise ValueError(f"writable symlink target refused in .deps: {target}")
                if stat.S_ISDIR(tst.st_mode):
                    tid = (tst.st_dev, tst.st_ino)
                    if tid not in visited_dirs:
                        visited_dirs.add(tid)
                        stack.append(target)
            elif stat.S_ISDIR(est.st_mode):
                if est.st_mode & 0o022:
                    raise ValueError(f"writable directory refused in .deps: {entry_path}")
                did = (est.st_dev, est.st_ino)
                if did not in visited_dirs:
                    visited_dirs.add(did)
                    stack.append(entry_path)
            elif stat.S_ISREG(est.st_mode):
                if est.st_mode & 0o022:
                    raise ValueError(f"writable file refused in .deps: {entry_path}")
            else:
                raise ValueError(f"unexpected special file in .deps: {entry_path}")


def validate_local_deps_usr(local_deps: Path | None, *, uid: int | None = None) -> Path | None:
    """Validate optional development `.deps/usr` directory or symlink and its canonical target.
    Returns the validated canonical `usr` directory if present, or None if absent; raises
    ValueError on unsafe ownership, writable permissions, non-directory targets, or dynamic
    loader / PATH delimiter tokens (`:`, `;`, `$`, or ASCII control bytes)."""
    if local_deps is None:
        return None
    my_uid = os.getuid() if uid is None else uid
    deps_parent = local_deps.parent
    try:
        pst = os.lstat(deps_parent)
    except FileNotFoundError:
        return None
    if stat.S_ISLNK(pst.st_mode) or not stat.S_ISDIR(pst.st_mode):
        raise ValueError(f"unsafe .deps directory entry: {deps_parent}")
    validate_ancestors(deps_parent, my_uid, allow_missing_leaf=False)
    if pst.st_uid not in (0, my_uid) or (pst.st_mode & 0o022):
        raise ValueError(f"untrusted ownership or writable mode on {deps_parent}")
    require_root = pst.st_uid == 0 and my_uid != 0

    try:
        ust = os.lstat(local_deps)
    except FileNotFoundError:
        return None
    if ust.st_uid not in (0, my_uid) or (require_root and ust.st_uid != 0):
        raise ValueError(f"untrusted owner on {local_deps}")
    if not stat.S_ISLNK(ust.st_mode) and not stat.S_ISDIR(ust.st_mode):
        raise ValueError(f"expected directory or symlink at {local_deps}")

    real_usr = Path(os.path.realpath(local_deps))
    real_text = str(real_usr)
    if (
        ":" in real_text
        or ";" in real_text
        or "$" in real_text
        or any(ord(ch) < 32 or ord(ch) == 127 for ch in real_text)
    ):
        raise ValueError(f"unsafe characters in canonical .deps/usr path: {real_usr}")
    try:
        validate_ancestors(real_usr, my_uid, allow_missing_leaf=False)
        rst = os.lstat(real_usr)
    except FileNotFoundError as err:
        raise ValueError(f"broken .deps/usr target: {local_deps}") from err
    if stat.S_ISLNK(rst.st_mode) or not stat.S_ISDIR(rst.st_mode):
        raise ValueError(f"canonical .deps/usr target is not a directory: {real_usr}")
    if rst.st_uid not in (0, my_uid) or (rst.st_mode & 0o022):
        raise ValueError(f"untrusted ownership or writable mode on {real_usr}")
    if require_root and rst.st_uid != 0:
        raise ValueError(f"root-owned helper tree cannot reference non-root .deps/usr: {real_usr}")

    for sub in ("bin", "lib"):
        sub_path = real_usr / sub
        try:
            sst = os.lstat(sub_path)
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(sst.st_mode) or not stat.S_ISDIR(sst.st_mode):
            raise ValueError(f"unsafe .deps/usr/{sub} entry: {sub_path}")
        if sst.st_uid not in (0, my_uid) or (sst.st_mode & 0o022):
            raise ValueError(f"untrusted ownership or writable mode on {sub_path}")
        if require_root and sst.st_uid != 0:
            raise ValueError(f"root-owned helper tree requires root-owned {sub_path}")
        _validate_deps_subtree_entries(sub_path, my_uid=my_uid, require_root=require_root)
    return real_usr


def validate_tablet_preload(helper: Path, *, uid: int | None = None) -> Path:
    my_uid = os.getuid() if uid is None else uid
    deps_parent = helper.parent
    try:
        pst = os.lstat(deps_parent)
    except FileNotFoundError as err:
        raise ValueError("run private-desktop/build-tablet before using --tablet") from err
    if stat.S_ISLNK(pst.st_mode) or not stat.S_ISDIR(pst.st_mode):
        raise ValueError(f"unsafe .deps directory entry: {deps_parent}")
    validate_ancestors(deps_parent, my_uid, allow_missing_leaf=False)
    if pst.st_uid not in (0, my_uid) or (pst.st_mode & 0o022):
        raise ValueError(f"untrusted ownership or writable mode on {deps_parent}")
    try:
        hst = os.lstat(helper)
    except FileNotFoundError as err:
        raise ValueError("run private-desktop/build-tablet before using --tablet") from err
    if stat.S_ISLNK(hst.st_mode) or not stat.S_ISREG(hst.st_mode):
        raise ValueError(f"tablet preload helper must be a regular file (no symlinks): {helper}")
    if hst.st_uid not in (0, my_uid) or (hst.st_mode & 0o022):
        raise ValueError(f"untrusted ownership or writable mode on {helper}")
    if pst.st_uid == 0 and my_uid != 0 and hst.st_uid != 0:
        raise ValueError(f"root-owned helper tree requires root-owned {helper}")
    return helper


def build_guest_env(
    *,
    runtime: Path,
    home: Path,
    local_deps: Path | None,
    dbus_name: str = "bus",
    wayland_path: Path | None = None,
    sway_path: Path | None = None,
    display: str | None = None,
    app_id: str | None = None,
    base_env: dict[str, str] | None = None,
) -> dict[str, str]:
    validated_deps = validate_local_deps_usr(local_deps)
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
    if validated_deps is not None:
        path_tail = env.get("PATH", "")
        env["PATH"] = f"{validated_deps}/bin:{path_tail}" if path_tail else f"{validated_deps}/bin"
        env["LD_LIBRARY_PATH"] = str(validated_deps / "lib")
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
        nodes = node.get("nodes", [])
        floating = node.get("floating_nodes", [])
        if not isinstance(nodes, list) or not isinstance(floating, list):
            raise RuntimeError("invalid Sway tree children")

        nid = node.get("id")
        if nid is not None and type(nid) is not int:
            raise RuntimeError("invalid Sway node id")

        pid = node.get("pid")
        if pid is not None and (type(pid) is not int or pid <= 0):
            raise RuntimeError("invalid Sway node pid")
        has_pid = pid is not None

        app_id = node.get("app_id")
        if app_id is not None and not isinstance(app_id, str):
            raise RuntimeError("invalid Sway node app_id")
        has_app_id = isinstance(app_id, str) and len(app_id) > 0

        shell = node.get("shell")
        if shell is not None and (not isinstance(shell, str) or len(shell) == 0):
            raise RuntimeError("invalid Sway node shell")
        has_shell = shell is not None

        win_id = node.get("window")
        if win_id is not None and (type(win_id) is not int or win_id <= 0):
            raise RuntimeError("invalid Sway node window")
        has_x11_win = win_id is not None

        has_client_indicator = has_pid or has_app_id or has_shell or has_x11_win
        if ntype in ("con", "floating_con"):
            if has_client_indicator:
                if nid is not None:
                    if nid not in seen_ids:
                        seen_ids.add(nid)
                        count += 1
                else:
                    count += 1
                continue
        elif has_client_indicator:
            raise RuntimeError(f"unexpected client indicator on Sway {ntype} node")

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
    if not raw or len(raw) > MAX_APP_ENV_BYTES:
        raise ValueError("invalid or oversized app-env response")
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ValueError(f"malformed app-env JSON: {error}") from error
    if not isinstance(data, dict) or type(data.get("v")) is not int or data["v"] != 1:
        raise ValueError("unsupported app-env version")
    missing = REQUIRED_APP_ENV_KEYS - data.keys()
    if missing:
        raise ValueError(f"incomplete app-env response missing keys: {sorted(missing)}")

    app_id = data["id"]
    if not isinstance(app_id, str) or not APP_ID_RE.fullmatch(app_id):
        raise ValueError("invalid app-env id")

    uid = os.getuid()
    runtime_path = _validate_private_dir_field(data["runtime"], "runtime", uid)
    home_path = _validate_private_dir_field(data["home"], "home", uid)

    rt_dir = open_session_dir(runtime_path, create=False, lock=False, check_sockets=False)
    try:
        wayland = _validate_socket_basename(rt_dir, data["wayland"], "wayland", uid)
        sway = _validate_socket_basename(rt_dir, data["sway"], "sway", uid)
        dbus = _validate_socket_basename(rt_dir, data["dbus"], "dbus", uid)
    finally:
        rt_dir.close()

    display = data["display"]
    if display is not None:
        if not isinstance(display, str) or not DISPLAY_RE.fullmatch(display):
            raise ValueError("invalid app-env display")

    scope = data["scope"]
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
    want_max: int | None,
    want_swap: int | None,
    *,
    pid: int | str = "self",
    proc_root: Path = Path("/proc"),
    cgroup_root: Path = Path("/sys/fs/cgroup"),
) -> tuple[str, int | None, int | None]:
    rel = read_unified_cgroup(pid, proc_root=proc_root)
    if Path(rel).name != unit:
        raise RuntimeError(f"process is not inside expected scope {unit} (got {rel})")
    cg_dir = cgroup_root / rel.lstrip("/")
    if not cg_dir.is_dir():
        raise RuntimeError(f"scope cgroup directory missing: {cg_dir}")
    if want_max is None:
        if want_swap is not None:
            raise RuntimeError("scope memory.swap.max requires memory.max")
        mem_max_file = cg_dir / "memory.max"
        try:
            raw_uncapped = mem_max_file.read_text().strip()
        except FileNotFoundError:
            return rel, None, None
        except OSError as error:
            raise RuntimeError(f"cannot read uncapped scope memory.max: {error}") from error
        if raw_uncapped != "max":
            raise RuntimeError(
                f"uncapped scope {unit} unexpectedly enforces memory.max={raw_uncapped!r} (expected 'max')"
            )
        return rel, None, None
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


def _unlink_if_same_id(dir_fd: int, name: str, expected_id: tuple[int, int]) -> None:
    try:
        cur = os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
    except FileNotFoundError:
        return
    if (cur.st_dev, cur.st_ino) == expected_id:
        try:
            os.unlink(name, dir_fd=dir_fd)
        except FileNotFoundError:
            pass


def publish_and_wait_scope_ack(
    session_dir: OwnedDir,
    *,
    token: str,
    unit: str,
    pid: int | None = None,
    ack_timeout: float = 5.0,
    _before_write=None,
    _before_link=None,
    _after_first_ack_miss=None,
) -> None:
    """Atomically publish complete `.scope-<token>` handshake via exclusive tmp + link
    and require a positive `.scope-<token>.ack` hard-link to the exact pinned inode
    before proceeding, keeping `pub_fd` open throughout so the inode cannot be reused."""
    if not SCOPE_TOKEN_RE.fullmatch(token):
        raise ValueError("invalid scope handshake token")
    my_pid = os.getpid() if pid is None else pid
    marker_name = f".scope-{token}"
    ack_name = f".scope-{token}.ack"
    tmp_name = f".scope-{token}.{my_pid}.tmp"
    payload = json.dumps({"pid": my_pid, "unit": unit}, separators=(",", ":")).encode("utf-8")

    pub_fd = os.open(
        tmp_name,
        os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
        0o600,
        dir_fd=session_dir.fd,
    )
    st = os.fstat(pub_fd)
    published_id = (st.st_dev, st.st_ino)
    published_marker = False

    def _has_valid_ack() -> bool:
        try:
            ack_st = os.stat(ack_name, dir_fd=session_dir.fd, follow_symlinks=False)
        except FileNotFoundError:
            return False
        if (ack_st.st_dev, ack_st.st_ino) != published_id:
            raise RuntimeError("scope handshake acknowledgement did not match published inode")
        return True

    try:
        try:
            if _before_write is not None:
                _before_write()
            view = memoryview(payload)
            written = 0
            while written < len(view):
                written += os.write(pub_fd, view[written:])
            if _before_link is not None:
                _before_link()
            try:
                tmp_cur = os.stat(tmp_name, dir_fd=session_dir.fd, follow_symlinks=False)
            except FileNotFoundError as error:
                raise RuntimeError("scope handshake temp file disappeared before publish") from error
            if (tmp_cur.st_dev, tmp_cur.st_ino) != published_id:
                raise RuntimeError("scope handshake temp file replaced before publish")
            os.link(
                tmp_name,
                marker_name,
                src_dir_fd=session_dir.fd,
                dst_dir_fd=session_dir.fd,
                follow_symlinks=False,
            )
            published_marker = True
        finally:
            _unlink_if_same_id(session_dir.fd, tmp_name, published_id)

        deadline = time.monotonic() + ack_timeout
        hook_called = False
        while time.monotonic() < deadline:
            if _has_valid_ack():
                return
            if _after_first_ack_miss is not None and not hook_called:
                hook_called = True
                _after_first_ack_miss()
            try:
                cur = os.stat(marker_name, dir_fd=session_dir.fd, follow_symlinks=False)
            except FileNotFoundError as error:
                if _has_valid_ack():
                    return
                raise RuntimeError(
                    "scope handshake marker disappeared without acknowledgement"
                ) from error
            if (cur.st_dev, cur.st_ino) != published_id:
                raise RuntimeError("scope handshake marker was replaced before acknowledgement")
            time.sleep(0.02)
        if _has_valid_ack():
            return
        raise RuntimeError("outer scope supervisor did not acknowledge startup")
    finally:
        try:
            if published_marker:
                _unlink_if_same_id(session_dir.fd, marker_name, published_id)
                _unlink_if_same_id(session_dir.fd, ack_name, published_id)
        finally:
            os.close(pub_fd)


def try_consume_scope_ack(
    norm_dir: Path,
    *,
    token: str,
    unit: str,
    uid: int | None = None,
    proc_root: Path = Path("/proc"),
    cgroup_root: Path = Path("/sys/fs/cgroup"),
    on_verified=None,
    _before_unlink=None,
) -> tuple[int, Path] | None:
    """Inspect and positively acknowledge `.scope-<token>` inside a pinned session directory
    by hard-linking `.scope-<token>.ack` to the verified marker inode after calling `on_verified`,
    leaving `marker_name` for the publisher's FD-pinned cleanup."""
    if not SCOPE_TOKEN_RE.fullmatch(token):
        raise ValueError("invalid scope handshake token")
    if not os.path.lexists(norm_dir):
        return None
    my_uid = os.getuid() if uid is None else uid
    outer_dir = open_session_dir(norm_dir, create=False, lock=False)
    marker_name = f".scope-{token}"
    ack_name = f".scope-{token}.ack"
    try:
        try:
            fd = os.open(
                marker_name,
                os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW | os.O_CLOEXEC,
                dir_fd=outer_dir.fd,
            )
        except FileNotFoundError:
            return None
        try:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode) or st.st_uid != my_uid or (st.st_mode & 0o077):
                raise RuntimeError("invalid scope handshake file permissions")
            marker_id = (st.st_dev, st.st_ino)
            chunks = bytearray()
            while len(chunks) <= 4096:
                try:
                    part = os.read(fd, 4097 - len(chunks))
                except BlockingIOError:
                    break
                if not part:
                    break
                chunks.extend(part)
            raw = bytes(chunks)
            if not raw or len(raw) > 4096:
                raise RuntimeError("invalid scope handshake payload length")
            data = json.loads(raw.decode("utf-8"))
            if not isinstance(data, dict):
                raise RuntimeError("invalid scope handshake payload")
            inner_pid = data.get("pid")
            inner_unit = data.get("unit")
            if type(inner_pid) is not int or inner_pid <= 0 or inner_unit != unit:
                raise RuntimeError("scope handshake payload mismatch")
            if os.stat(proc_root / str(inner_pid)).st_uid != my_uid:
                raise RuntimeError("scope handshake PID owner mismatch")
            inner_rel = read_unified_cgroup(inner_pid, proc_root=proc_root)
            if Path(inner_rel).name != unit:
                raise RuntimeError(f"inner launcher cgroup {inner_rel} does not match {unit}")
            verified_cg = cgroup_root / inner_rel.lstrip("/")
            if _before_unlink is not None:
                _before_unlink()
            if not outer_dir.matches_path():
                raise RuntimeError("session directory replaced during scope handshake")
            try:
                cur = os.stat(marker_name, dir_fd=outer_dir.fd, follow_symlinks=False)
            except FileNotFoundError as error:
                raise RuntimeError("scope handshake marker disappeared before acknowledgement") from error
            if (cur.st_dev, cur.st_ino) != marker_id:
                raise RuntimeError("scope handshake marker replaced before acknowledgement")
            # Duplicate and transfer an open marker FD to the outer supervisor BEFORE publishing
            # `.ack` so `verified_cg_dir` is registered and the marker inode stays pinned through
            # final supervisor teardown!
            if on_verified is not None:
                pinned_fd = os.dup(fd)
                os.set_inheritable(pinned_fd, False)
                on_verified(unit, verified_cg, marker_id, pinned_fd, (outer_dir.dev, outer_dir.ino))
            os.link(
                marker_name,
                ack_name,
                src_dir_fd=outer_dir.fd,
                dst_dir_fd=outer_dir.fd,
                follow_symlinks=False,
            )
            return inner_pid, verified_cg
        finally:
            os.close(fd)
    finally:
        outer_dir.close()


def cleanup_scope_ack_if_same(
    norm_dir: Path,
    token: str,
    marker_id: tuple[int, int] | None,
    pinned_fd: int = -1,
    expected_dir_id: tuple[int, int] | None = None,
) -> None:
    try:
        if marker_id is None or pinned_fd < 0:
            return
        st = os.fstat(pinned_fd)
        if (st.st_dev, st.st_ino) != marker_id:
            return
        try:
            lst = os.lstat(norm_dir)
        except (FileNotFoundError, NotADirectoryError):
            return
        uid = os.getuid()
        if not stat.S_ISDIR(lst.st_mode) or lst.st_uid != uid or (lst.st_mode & 0o077) != 0:
            return
        if expected_dir_id is not None and (lst.st_dev, lst.st_ino) != expected_dir_id:
            return
        try:
            outer_dir = open_session_dir(norm_dir, create=False, lock=False)
        except (FileNotFoundError, NotADirectoryError):
            return
        except ValueError as err:
            cause = err.__cause__
            if isinstance(cause, (FileNotFoundError, NotADirectoryError)):
                return
            if isinstance(cause, OSError) and cause.errno == errno.ELOOP:
                return
            if isinstance(cause, OSError):
                raise cause from err
            msg = str(err)
            if (
                "symlink component refused" in msg
                or "expected a directory" in msg
                or "non-directory ancestor" in msg
                or "must be owned by you with mode 0700" in msg
                or "changed during open" in msg
            ):
                return
            raise
        try:
            if expected_dir_id is not None and (outer_dir.dev, outer_dir.ino) != expected_dir_id:
                return
            _unlink_if_same_id(outer_dir.fd, f".scope-{token}.ack", marker_id)
            _unlink_if_same_id(outer_dir.fd, f".scope-{token}", marker_id)
        finally:
            outer_dir.close()
    finally:
        if pinned_fd >= 0:
            os.close(pinned_fd)


def scope_is_empty(cg_dir: Path) -> bool:
    """Confirm cgroup v2 scope disappearance or `populated 0` across the entire subtree."""
    try:
        st = os.lstat(cg_dir)
    except FileNotFoundError:
        return True
    except OSError:
        return False
    if not stat.S_ISDIR(st.st_mode):
        return False

    events_raw = _read_bounded(cg_dir / "cgroup.events", limit=16384)
    if events_raw is None:
        try:
            os.lstat(cg_dir)
        except FileNotFoundError:
            return True
        return False
    populated: str | None = None
    for line in events_raw.decode("utf-8", errors="replace").splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0] == "populated":
            populated = parts[1]
            break
    if populated != "0":
        return False

    procs_raw = _read_bounded(cg_dir / "cgroup.procs", limit=16384)
    if procs_raw is None:
        try:
            os.lstat(cg_dir)
        except FileNotFoundError:
            return True
        return False
    return procs_raw.strip() == b""


def cleanup_verified_scope(
    verified_unit: str | None,
    verified_cg_dir: Path | None,
    *,
    systemctl: str,
    deadline: float | None = None,
) -> bool:
    """Kill and stop a verified transient scope and confirm no processes remain."""
    if verified_cg_dir is None:
        return True
    eff_deadline = (time.monotonic() + 3.5) if deadline is None else deadline
    if verified_cg_dir.is_dir():
        kill_knob = verified_cg_dir / "cgroup.kill"
        if kill_knob.is_file():
            try:
                kill_knob.write_text("1\n")
            except OSError as error:
                print(
                    f"private desktop: cgroup.kill failed on {verified_cg_dir}: {error}",
                    file=sys.stderr,
                )
    if verified_unit is not None and verified_cg_dir.is_dir():
        stop_timeout = max(0.5, min(3.0, eff_deadline - time.monotonic()))
        try:
            res = subprocess.run(
                [systemctl, "--user", "--no-ask-password", "stop", verified_unit],
                capture_output=True,
                text=True,
                timeout=stop_timeout,
                check=False,
            )
            if res.returncode != 0 and verified_cg_dir.exists():
                detail = res.stderr.strip() or f"exit {res.returncode}"
                print(
                    f"private desktop: systemctl stop {verified_unit} returned {detail}",
                    file=sys.stderr,
                )
        except (OSError, subprocess.SubprocessError) as error:
            print(
                f"private desktop: systemctl stop {verified_unit} failed: {error}",
                file=sys.stderr,
            )

    settle_until = min(eff_deadline, time.monotonic() + 1.5)
    while True:
        if scope_is_empty(verified_cg_dir):
            return True
        if time.monotonic() >= settle_until:
            return scope_is_empty(verified_cg_dir)
        time.sleep(0.03)


def join_verified_scope(
    expected_scope: str,
    peer_pid: int,
    pin: PinnedSocket,
    *,
    memory_capped: bool | None = True,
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
    mem_max_path = cg_dir / "memory.max"
    if memory_capped is True:
        try:
            raw_limit = mem_max_path.read_text().strip()
        except OSError as error:
            raise RuntimeError(f"cannot verify capped scope memory.max: {error}") from error
        if not raw_limit.isdigit() or int(raw_limit) <= 0:
            raise RuntimeError(
                f"expected numeric memory.max on capped scope {expected_scope}, got {raw_limit!r}"
            )
        effective_capped = True
    elif memory_capped is False:
        try:
            raw_uncapped = mem_max_path.read_text().strip()
        except FileNotFoundError:
            raw_uncapped = "max"
        except OSError as error:
            raise RuntimeError(f"cannot verify uncapped scope memory.max: {error}") from error
        if raw_uncapped != "max":
            raise RuntimeError(
                f"expected memory.max='max' on uncapped scope {expected_scope}, got {raw_uncapped!r}"
            )
        effective_capped = False
    else:
        # Legacy registered lazy peer lacking `memory_capped` in `["info"]`: infer capped vs
        # uncapped strictly from the verified peer cgroup leaf (`memory.max`).
        try:
            raw_inferred = mem_max_path.read_text().strip()
        except FileNotFoundError:
            effective_capped = False
        except OSError as error:
            raise RuntimeError(f"cannot inspect peer scope memory.max: {error}") from error
        else:
            if raw_inferred == "max":
                effective_capped = False
            elif raw_inferred.isdigit() and int(raw_inferred) > 0:
                effective_capped = True
            else:
                raise RuntimeError(
                    f"invalid peer scope memory.max on {expected_scope}: {raw_inferred!r}"
                )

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
            scope_kind = "memory scope" if effective_capped else "scope"
            raise RuntimeError(
                f"cannot join private desktop {scope_kind} {expected_scope} ({error}); "
                "run from the same user session or launch directly via private-desktop/start -- PROGRAM"
            ) from error
        joined_rel = read_unified_cgroup("self", proc_root=proc_root)
        if joined_rel != peer_rel:
            raise RuntimeError(f"scope migration into {expected_scope} was not applied")
    if effective_capped:
        raise_oom_score_adj(300)


class ManagedGroup:
    """Process-group leader observed exclusively via waitid(WNOWAIT) until reap()
    so its PGID stays pinned in the kernel process table and lost ownership (ECHILD)
    never signals an unowned PGID."""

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
            if self.proc.returncode is None:
                self.proc.returncode = 0
            return "lost"
        if res is None:
            return "live"
        if res.si_code == os.CLD_EXITED:
            self.zombie_code = res.si_status
        else:
            self.zombie_code = 128 + res.si_status
        return "zombie"

    def exited_status(self) -> int | None:
        if self.reaped_code is not None:
            return self.reaped_code
        state = self.probe_ownership()
        if state == "live":
            return None
        if state == "zombie":
            return self.zombie_code
        # Ownership lost unexpectedly: report exited so caller stops running and runs teardown
        # (which sees self.lost_ownership == True, skips killpg, and fails closed).
        return 1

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
                if self.proc.returncode is None:
                    self.proc.returncode = 0
                return None
            if res is not None:
                if res.si_code == os.CLD_EXITED:
                    raw_rc = res.si_status
                    code = res.si_status
                else:
                    raw_rc = -res.si_status
                    code = 128 + res.si_status
                self.proc.returncode = raw_rc
                self.reaped_code = code
                return code
            if time.monotonic() >= end:
                return None
            time.sleep(min(0.02, max(0.005, end - time.monotonic())))


def stop_managed_groups(
    groups: list[ManagedGroup],
    *,
    grace_s: float = 1.0,
    deadline: float | None = None,
) -> bool:
    if not groups:
        return True
    now = time.monotonic()
    hard_deadline = (now + 5.0) if deadline is None else deadline
    term_deadline = min(now + grace_s, hard_deadline)

    ok = True
    active: list[ManagedGroup] = []
    for g in groups:
        state = g.probe_ownership()
        if state == "reaped":
            continue
        if state == "lost":
            ok = False
            print(
                f"private desktop: lost child ownership for group {g.pid}; skipping SIGTERM",
                file=sys.stderr,
            )
            continue
        try:
            os.killpg(g.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        active.append(g)

    while active and time.monotonic() < term_deadline:
        still_live = False
        for g in active:
            state = g.probe_ownership()
            if state == "lost":
                ok = False
            elif state == "live":
                still_live = True
        if not still_live:
            break
        time.sleep(min(0.02, max(0.005, term_deadline - time.monotonic())))

    for g in active:
        state = g.probe_ownership()
        if state == "reaped":
            continue
        if state == "lost":
            ok = False
            print(
                f"private desktop: lost child ownership for group {g.pid}; skipping SIGKILL",
                file=sys.stderr,
            )
            continue
        try:
            os.killpg(g.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    for g in active:
        if g.lost_ownership:
            ok = False
            continue
        left = max(0.05, hard_deadline - time.monotonic())
        if g.reap(timeout=left) is None:
            ok = False
            if not g.lost_ownership:
                print(f"private desktop: timed out reaping child group {g.pid}", file=sys.stderr)
    return ok


def parse_stat_state_and_starttime(stat_bytes: bytes) -> tuple[bytes, bytes, int] | None:
    idx = stat_bytes.rfind(b")")
    if idx < 0:
        return None
    fields = stat_bytes[idx + 1 :].split()
    if len(fields) <= 19:
        return None
    state = fields[0]
    sid_raw = fields[3]
    ticks = fields[19]
    if not ticks.isdigit() or not sid_raw.lstrip(b"-").isdigit():
        return None
    return state, ticks, int(sid_raw)


def parse_stat_state_pgrp_and_starttime(stat_bytes: bytes) -> tuple[bytes, int, bytes] | None:
    idx = stat_bytes.rfind(b")")
    if idx < 0:
        return None
    fields = stat_bytes[idx + 1 :].split()
    if len(fields) <= 19:
        return None
    state = fields[0]
    pgrp_raw = fields[2]
    ticks = fields[19]
    if not ticks.isdigit() or not pgrp_raw.lstrip(b"-").isdigit():
        return None
    return state, int(pgrp_raw), ticks


def parse_stat_pgrp_and_starttime(stat_bytes: bytes) -> tuple[int, bytes] | None:
    parsed = parse_stat_state_pgrp_and_starttime(stat_bytes)
    return (parsed[1], parsed[2]) if parsed is not None else None


def parse_stat_starttime(stat_bytes: bytes) -> bytes | None:
    parsed = parse_stat_state_and_starttime(stat_bytes)
    return parsed[1] if parsed is not None else None


def require_working_pidfd(*, proc_root: Path = Path("/proc")) -> None:
    open_fn = getattr(os, "pidfd_open", None)
    send_fn = getattr(signal, "pidfd_send_signal", None)
    if open_fn is None or send_fn is None:
        raise RuntimeError("lazy private desktop requires Linux pidfd_open and pidfd_send_signal")
    raw_stat = _read_bounded(proc_root / "self" / "stat", limit=16384)
    if not raw_stat or parse_stat_state_and_starttime(raw_stat) is None:
        raise RuntimeError(f"lazy private desktop requires readable procfs stat under {proc_root}")
    try:
        fd = open_fn(os.getpid(), 0)
    except OSError as err:
        raise RuntimeError(f"lazy private desktop requires working pidfd_open: {err}") from err
    try:
        send_fn(fd, 0)
    except OSError as err:
        raise RuntimeError(
            f"lazy private desktop requires working pidfd_send_signal: {err}"
        ) from err
    finally:
        os.close(fd)


class _ProcInspectError(Exception):
    """Raised when a same-UID /proc/<pid> entry fails inspection for reasons other than exit."""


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


def _read_bounded_strict(path: Path, limit: int = 16384) -> bytes | None:
    """Read a small procfs file (`stat`), returning None on vanished PID (`ENOENT`/`ESRCH`)
    and raising `_ProcInspectError` on permission/I/O/truncation failures."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC)
    except (FileNotFoundError, ProcessLookupError):
        return None
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ESRCH):
            return None
        raise _ProcInspectError(f"cannot open {path}: {err}") from err
    try:
        chunks = bytearray()
        while len(chunks) <= limit:
            try:
                part = os.read(fd, min(16384, limit + 1 - len(chunks)))
            except (FileNotFoundError, ProcessLookupError):
                return None
            except OSError as err:
                if err.errno in (errno.ENOENT, errno.ESRCH):
                    return None
                raise _ProcInspectError(f"cannot read {path}: {err}") from err
            if not part:
                return bytes(chunks)
            chunks.extend(part)
        raise _ProcInspectError(f"oversized procfs file {path}")
    finally:
        os.close(fd)


def _stream_environ_has_markers(
    env_path: Path,
    want_id: bytes,
    want_rt: bytes,
    *,
    owner_uid: int | None = None,
    max_stream_bytes: int = 64 << 20,
    max_entry_bytes: int = 4 << 20,
) -> bool | None:
    """Stream NUL-delimited `/proc/<pid>/environ` without a 256 KiB whole-file cap.
    Returns True on match, False ONLY when `environ` was readable and lacked both session
    markers, None if the PID vanished, and ALWAYS raises `_ProcInspectError` on `EACCES` or
    any other read/inspection failure (never treating unreadable `environ` as a clean negative)."""
    _ = owner_uid
    try:
        fd = os.open(env_path, os.O_RDONLY | os.O_CLOEXEC)
    except (FileNotFoundError, ProcessLookupError):
        return None
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ESRCH):
            return None
        raise _ProcInspectError(f"cannot open {env_path}: {err}") from err

    found_id = False
    found_rt = False
    total = 0
    carry = bytearray()
    want_max_len = max(len(want_id), len(want_rt))
    oversized_entry = False
    try:
        while True:
            try:
                chunk = os.read(fd, 65536)
            except (FileNotFoundError, ProcessLookupError):
                return None
            except OSError as err:
                if err.errno in (errno.ENOENT, errno.ESRCH):
                    return None
                raise _ProcInspectError(f"cannot read {env_path}: {err}") from err
            if not chunk:
                if carry and not oversized_entry:
                    entry = bytes(carry)
                    if entry == want_id:
                        found_id = True
                    elif entry == want_rt:
                        found_rt = True
                return found_id and found_rt
            total += len(chunk)
            if total > max_stream_bytes:
                raise _ProcInspectError(
                    f"environ stream exceeded {max_stream_bytes} bytes: {env_path}"
                )
            start = 0
            while True:
                nul_idx = chunk.find(b"\0", start)
                if nul_idx < 0:
                    rem = chunk[start:]
                    if not oversized_entry:
                        if len(carry) + len(rem) > max(want_max_len + 1, max_entry_bytes):
                            carry.clear()
                            oversized_entry = True
                        else:
                            carry.extend(rem)
                    break
                if not oversized_entry:
                    if carry:
                        carry.extend(chunk[start:nul_idx])
                        entry = bytes(carry)
                        carry.clear()
                    else:
                        entry = chunk[start:nul_idx]
                    if entry == want_id:
                        found_id = True
                    elif entry == want_rt:
                        found_rt = True
                    if found_id and found_rt:
                        return True
                else:
                    carry.clear()
                    oversized_entry = False
                start = nul_idx + 1
    finally:
        os.close(fd)


def _read_unified_cgroup_parts_strict(
    pdir: Path,
    *,
    strict: bool,
) -> tuple[tuple[str, ...] | None, bool]:
    """Read unified cgroup v2 path components from world-readable `/proc/<pid>/cgroup`.
    Returns `(parts_tuple, vanished)`. Raises `_ProcInspectError` when `strict=True` and
    `cgroup` is unreadable or malformed while the process still exists."""
    try:
        raw_cg = _read_bounded_strict(pdir / "cgroup", limit=16384)
    except _ProcInspectError:
        if strict:
            raise
        return None, False
    if raw_cg is None:
        return None, True
    lines = [ln for ln in raw_cg.decode("utf-8", errors="replace").splitlines() if ln]
    if len(lines) != 1 or not lines[0].startswith("0::"):
        if strict:
            raise _ProcInspectError(f"non-unified or malformed cgroup for {pdir}")
        return None, False
    rel = lines[0][3:].strip()
    if not rel.startswith("/") or ".." in Path(rel).parts:
        if strict:
            raise _ProcInspectError(f"invalid cgroup path for {pdir}: {rel!r}")
        return None, False
    return Path(rel).parts, False


def _normalize_scope_prefix_parts(scope_spec: str) -> tuple[str, ...]:
    """Normalize a verified unified cgroup v2 scope subtree path (e.g.
    `/user.slice/.../cua-<id>.scope`) into exact path components."""
    if not isinstance(scope_spec, str) or not scope_spec.startswith("/"):
        raise ValueError(f"verified scope path must be an absolute unified cgroup path: {scope_spec!r}")
    parts = Path(scope_spec).parts
    if len(parts) < 2 or ".." in parts:
        raise ValueError(f"invalid verified scope path: {scope_spec!r}")
    return parts


def _cgroup_parts_within_scope(
    cg_parts: tuple[str, ...], scope_prefix_parts: tuple[str, ...]
) -> bool:
    return (
        len(cg_parts) >= len(scope_prefix_parts)
        and cg_parts[: len(scope_prefix_parts)] == scope_prefix_parts
    )


def _classify_zombie_thread_group(
    pid: int,
    ticks: bytes,
    *,
    uid: int,
    proc_root: Path,
    strict: bool,
    pidfd_open=None,
    pidfd_poll=None,
) -> str:
    """Classify a `Z`/`X`/`x` task via kernel `pidfd` thread-group exit readiness.
    On Linux 5.15 (`cross-orin`), `/proc/<zombie>/environ` raises `EACCES` instead of `ESRCH`;
    meanwhile `pidfd_open(pid, 0)` raises `ESRCH` once `thread_group_exited(pid)` is true (Linux
    < 6.9) or returns a `POLLIN`-ready `pidfd` (Linux >= 6.9), whereas a zombie thread-group
    leader with live sibling threads opens a non-ready `pidfd` (`poll(0) == []`)."""
    if proc_root != Path("/proc") and pidfd_open is _DEFAULT_FN:
        return "unknown"
    open_fn = getattr(os, "pidfd_open", None) if pidfd_open is _DEFAULT_FN else pidfd_open
    if open_fn is None:
        return "unknown"
    try:
        pfd = open_fn(pid, 0)
    except ProcessLookupError:
        return "dead"
    except OSError as err:
        if err.errno in (errno.ESRCH, errno.ENOENT):
            return "dead"
        return "unknown"
    try:
        inc = _verify_pid_incarnation(
            pid, ticks, uid=uid, proc_root=proc_root, strict=strict
        )
        if inc is None or inc is False:
            return "dead"
        if pidfd_poll is None:
            try:
                if stat.S_ISCHR(os.fstat(pfd).st_mode):
                    return "unknown"
            except OSError:
                return "unknown"
        exited, poll_err = _pidfd_poll_exited(pfd, poll_fn=pidfd_poll)
        if poll_err is not None:
            return "unknown"
        return "dead" if exited else "live_siblings"
    finally:
        os.close(pfd)


def match_session_orphan(
    pid: int,
    *,
    uid: int,
    want_id: bytes,
    want_rt: bytes,
    exclude_pgids: set[int] | None = None,
    min_starttime: int | None = None,
    scope_unit: str | None = None,
    proc_root: Path = Path("/proc"),
    pidfd_open=None,
    pidfd_poll=None,
    strict: bool = False,
) -> bytes | None:
    if pidfd_open is None:
        pidfd_open = _DEFAULT_FN
    scope_prefix_parts = (
        _normalize_scope_prefix_parts(scope_unit) if scope_unit is not None else None
    )
    pdir = proc_root / str(pid)
    try:
        st = os.stat(pdir)
    except (FileNotFoundError, ProcessLookupError):
        return None
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ESRCH):
            return None
        if strict:
            raise _ProcInspectError(f"cannot stat {pdir}: {err}") from err
        return None
    if st.st_uid != uid:
        return None
    try:
        raw_stat = _read_bounded_strict(pdir / "stat", limit=16384)
    except _ProcInspectError:
        if strict:
            raise
        return None
    if raw_stat is None:
        return None
    parsed = parse_stat_state_pgrp_and_starttime(raw_stat)
    if parsed is None:
        if strict:
            raise _ProcInspectError(f"malformed stat for {pdir}")
        return None
    state, pgrp, ticks = parsed
    if exclude_pgids and pgrp in exclude_pgids:
        return None
    if min_starttime is not None and int(ticks) < min_starttime:
        return None

    zombie_group_state: str | None = None
    if state in (b"Z", b"X", b"x"):
        zombie_group_state = _classify_zombie_thread_group(
            pid,
            ticks,
            uid=uid,
            proc_root=proc_root,
            strict=strict,
            pidfd_open=pidfd_open,
            pidfd_poll=pidfd_poll,
        )
        if zombie_group_state == "dead":
            return None

    # When a dedicated per-session cgroup v2 scope subtree is active, `/proc/<pid>/cgroup`
    # (mode 0444 even under `PR_SET_DUMPABLE=0`) provides independent per-session membership proof:
    # - Processes inside the exact verified scope root or its delegated descendants belong to
    #   this session even if `environ` was cleared or became nondumpable (`EACCES`).
    # - Out-of-scope processes with unreadable `environ` (`EACCES`) are positively proved not
    #   to belong to this session's scope (never signaled; readable `environ` is still checked).
    if scope_prefix_parts is not None:
        cg_parts, vanished = _read_unified_cgroup_parts_strict(pdir, strict=strict)
        if vanished:
            return None
        if cg_parts is not None and _cgroup_parts_within_scope(cg_parts, scope_prefix_parts):
            return ticks
        if zombie_group_state == "live_siblings":
            if cg_parts is not None:
                return None
            if strict:
                raise _ProcInspectError(
                    f"cannot inspect {pdir}/environ: zombie leader {pid} still has live sibling threads"
                )
            return None
        try:
            matched = _stream_environ_has_markers(
                pdir / "environ", want_id, want_rt, owner_uid=uid
            )
        except _ProcInspectError:
            if cg_parts is not None:
                return None
            if strict:
                raise
            return None
        return ticks if matched else None

    if zombie_group_state == "live_siblings":
        if strict:
            raise _ProcInspectError(
                f"cannot inspect {pdir}/environ: zombie leader {pid} still has live sibling threads"
            )
        return None

    try:
        matched = _stream_environ_has_markers(
            pdir / "environ", want_id, want_rt, owner_uid=uid
        )
    except _ProcInspectError:
        if strict:
            raise
        return None
    if not matched:
        return None
    return ticks


def _scan_session_orphans_with_errors(
    app_id: str,
    runtime: Path,
    *,
    uid: int | None = None,
    exclude_pids: set[int] | None = None,
    exclude_pgids: set[int] | None = None,
    min_starttime: int | None = None,
    scope_unit: str | None = None,
    proc_root: Path = Path("/proc"),
    pidfd_open=None,
    pidfd_poll=None,
    strict_proc: bool = False,
) -> tuple[dict[int, bytes], list[str]]:
    if pidfd_open is None:
        pidfd_open = _DEFAULT_FN
    my_uid = os.getuid() if uid is None else uid
    skip = {os.getpid()} | (exclude_pids or set())
    want_id = f"KMSCUA_APP_ID={app_id}".encode()
    want_rt = b"XDG_RUNTIME_DIR=" + os.fsencode(runtime)
    found: dict[int, bytes] = {}
    errors: list[str] = []
    try:
        names = os.listdir(proc_root)
    except OSError:
        if strict_proc:
            raise
        return found, errors
    for entry in names:
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid in skip:
            continue
        try:
            ticks = match_session_orphan(
                pid,
                uid=my_uid,
                want_id=want_id,
                want_rt=want_rt,
                exclude_pgids=exclude_pgids,
                min_starttime=min_starttime,
                scope_unit=scope_unit,
                proc_root=proc_root,
                pidfd_open=pidfd_open,
                pidfd_poll=pidfd_poll,
                strict=strict_proc,
            )
        except _ProcInspectError as err:
            errors.append(str(err))
            continue
        if ticks is not None:
            found[pid] = ticks
    return found, errors


def scan_session_orphans(
    app_id: str,
    runtime: Path,
    *,
    uid: int | None = None,
    exclude_pids: set[int] | None = None,
    exclude_pgids: set[int] | None = None,
    min_starttime: int | None = None,
    scope_unit: str | None = None,
    proc_root: Path = Path("/proc"),
    pidfd_open=None,
    pidfd_poll=None,
    strict_proc: bool = False,
) -> dict[int, bytes]:
    found, errors = _scan_session_orphans_with_errors(
        app_id,
        runtime,
        uid=uid,
        exclude_pids=exclude_pids,
        exclude_pgids=exclude_pgids,
        min_starttime=min_starttime,
        scope_unit=scope_unit,
        proc_root=proc_root,
        pidfd_open=pidfd_open,
        pidfd_poll=pidfd_poll,
        strict_proc=strict_proc,
    )
    if strict_proc and errors:
        raise OSError(errno.EACCES, "; ".join(errors[:3]))
    return found


_DEFAULT_FN = object()


def _verify_pid_incarnation(
    pid: int,
    expected_ticks: bytes,
    *,
    uid: int,
    proc_root: Path,
    strict: bool,
) -> bool | None:
    """Verify `/proc/<pid>` is still owned by `uid` with `stat` starttime == `expected_ticks`.
    Returns True if matching, False if replaced, None if vanished, and raises
    `_ProcInspectError` when `strict=True` and `/proc/<pid>/stat` is unreadable/malformed."""
    pdir = proc_root / str(pid)
    try:
        st = os.stat(pdir)
    except (FileNotFoundError, ProcessLookupError):
        return None
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ESRCH):
            return None
        if strict:
            raise _ProcInspectError(f"cannot stat {pdir}: {err}") from err
        return None
    if st.st_uid != uid:
        return False
    raw_stat = _read_bounded_strict(pdir / "stat", limit=16384)
    if raw_stat is None:
        return None
    parsed = parse_stat_pgrp_and_starttime(raw_stat)
    if parsed is None:
        if strict:
            raise _ProcInspectError(f"malformed stat for {pdir}")
        return False
    return parsed[1] == expected_ticks


def signal_verified_orphan(
    pid: int,
    ticks: bytes,
    sig: int,
    *,
    app_id: str,
    runtime: Path,
    uid: int | None = None,
    scope_unit: str | None = None,
    proc_root: Path = Path("/proc"),
    pidfd_open=_DEFAULT_FN,
    pidfd_send=_DEFAULT_FN,
    strict: bool = False,
) -> bool:
    """Revalidate `(pid, ticks, markers/scope)` after opening a `pidfd` and deliver `sig`.
    Returns True ONLY when `sig` was positively delivered, False when the target vanished
    (`ESRCH`/`ENOENT`) or changed identity before delivery, and raises `OSError` /
    `_ProcInspectError` on inspection or pidfd delivery failures."""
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
        raise
    try:
        cur_ticks = match_session_orphan(
            pid,
            uid=my_uid,
            want_id=want_id,
            want_rt=want_rt,
            scope_unit=scope_unit,
            proc_root=proc_root,
            pidfd_open=open_fn,
            strict=strict,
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
            raise
    finally:
        os.close(fd)


def _pidfd_poll_exited(pfd: int, *, poll_fn=None) -> tuple[bool, str | None]:
    """Require positive `POLLIN` readiness (without `POLLERR`/`POLLNVAL`) on a retained `pidfd`.
    Bare `POLLHUP` without `POLLIN` or any `poll` error is treated as indeterminate `(False, err)`."""
    try:
        if poll_fn is not None:
            ev = poll_fn(pfd)
        else:
            poller = select.poll()
            poller.register(pfd, select.POLLIN)
            ev = poller.poll(0)
    except OSError as err:
        return False, f"pidfd poll failed: {err}"
    bad_mask = getattr(select, "POLLERR", 0x08) | getattr(select, "POLLNVAL", 0x20)
    hup_mask = getattr(select, "POLLHUP", 0x10)
    for fd, rev in ev:
        if fd != pfd:
            continue
        if (rev & bad_mask) != 0:
            return False, f"pidfd poll error event 0x{rev:x}"
        if (rev & select.POLLIN) != 0:
            return True, None
        if (rev & hup_mask) != 0:
            return False, "indeterminate bare POLLHUP on pidfd without POLLIN"
    return False, None


def sweep_session_orphans(
    app_id: str,
    runtime: Path,
    *,
    exclude_pids: set[int] | None = None,
    exclude_pgids: set[int] | None = None,
    min_starttime: int | None = None,
    scope_unit: str | None = None,
    cgroup_root: Path = Path("/sys/fs/cgroup"),
    grace_s: float = 1.0,
    deadline: float | None = None,
    proc_root: Path = Path("/proc"),
    pidfd_open=_DEFAULT_FN,
    pidfd_send=_DEFAULT_FN,
    pidfd_poll=None,
    scan_fn=None,
    require_pidfd: bool = False,
) -> bool:
    _ = cgroup_root
    if scope_unit is not None:
        _normalize_scope_prefix_parts(scope_unit)
    open_fn = getattr(os, "pidfd_open", None) if pidfd_open is _DEFAULT_FN else pidfd_open
    send_fn = getattr(signal, "pidfd_send_signal", None) if pidfd_send is _DEFAULT_FN else pidfd_send
    if open_fn is None or send_fn is None:
        if require_pidfd:
            _log_stderr("private desktop: pidfd unavailable; refusing lazy session teardown success")
            return False
        _log_stderr("private desktop: pidfd unavailable; skipping detached orphan sweep")
        return True

    my_uid = os.getuid()
    real_proc = proc_root == Path("/proc") and pidfd_open is _DEFAULT_FN and pidfd_poll is None
    scan_errors: list[str] = []
    fatal_scan_oserror = False

    now = time.monotonic()
    hard_deadline = (now + 3.0) if deadline is None else deadline
    kill_reserve = min(0.25, max(0.05, max(0.0, hard_deadline - now) * 0.25))
    term_deadline = min(now + grace_s, max(now, hard_deadline - kill_reserve))
    warned_blocked = False
    signal_failed = False
    # Retain open verified `pidfd`s across Pass 1 -> grace -> Pass 2 (`SIGKILL`) -> confirmed
    # `POLLIN` exit so a matched orphan that later sets `PR_SET_DUMPABLE=0`, clears `environ`, or
    # suffers a transient procfs `stat`/`listdir` error can NEVER drop out of escalation!
    pinned: dict[tuple[int, bytes], int] = {}
    termed: set[tuple[int, bytes]] = set()
    confirmed_exited: set[tuple[int, bytes]] = set()
    consecutive_empty = 0

    def _is_always_ready_mock_fd(pfd: int) -> bool:
        if real_proc or pidfd_poll is not None:
            return False
        try:
            return stat.S_ISCHR(os.fstat(pfd).st_mode)
        except OSError:
            return False

    def _safe_same_incarnation(pid_k: int, ticks_k: bytes) -> bool:
        try:
            return (
                _verify_pid_incarnation(
                    pid_k, ticks_k, uid=my_uid, proc_root=proc_root, strict=require_pidfd
                )
                is True
            )
        except (_ProcInspectError, OSError) as err:
            scan_errors.append(str(err))
            return False

    def _default_scan() -> dict[int, bytes]:
        nonlocal fatal_scan_oserror
        known_same_incarnation: set[int] = set()
        for (pid_k, ticks_k), pfd_k in list(pinned.items()):
            if not _is_always_ready_mock_fd(pfd_k) and _safe_same_incarnation(pid_k, ticks_k):
                known_same_incarnation.add(pid_k)
        for pid_k, ticks_k in list(confirmed_exited):
            if _safe_same_incarnation(pid_k, ticks_k):
                known_same_incarnation.add(pid_k)
        eff_exclude = (
            known_same_incarnation
            if exclude_pids is None
            else (exclude_pids | known_same_incarnation)
        )
        try:
            found, errs = _scan_session_orphans_with_errors(
                app_id,
                runtime,
                exclude_pids=eff_exclude,
                exclude_pgids=exclude_pgids,
                min_starttime=min_starttime,
                scope_unit=scope_unit,
                proc_root=proc_root,
                pidfd_open=open_fn,
                pidfd_poll=pidfd_poll,
                strict_proc=require_pidfd,
            )
        except (_ProcInspectError, OSError) as err:
            if isinstance(err, OSError) and not fatal_scan_oserror:
                fatal_scan_oserror = True
                _log_stderr(f"private desktop: orphan scan failed: {err}")
            scan_errors.append(str(err))
            return {}
        if errs:
            scan_errors.extend(errs)
        return found

    raw_scan = _default_scan if scan_fn is None else scan_fn

    def do_scan() -> dict[int, bytes]:
        nonlocal fatal_scan_oserror
        try:
            raw = raw_scan()
        except (_ProcInspectError, OSError) as err:
            if isinstance(err, OSError) and not fatal_scan_oserror:
                fatal_scan_oserror = True
                _log_stderr(f"private desktop: orphan scan failed: {err}")
            scan_errors.append(str(err))
            return {}
        if not confirmed_exited:
            return raw
        return {
            pid_v: ticks_v
            for pid_v, ticks_v in raw.items()
            if (pid_v, ticks_v) not in confirmed_exited
        }

    def _close_all_pinned() -> None:
        for pfd in list(pinned.values()):
            try:
                os.close(pfd)
            except OSError:
                pass
        pinned.clear()

    def _prune_exited_pinned(current_procs: dict[int, bytes]) -> None:
        nonlocal signal_failed, warned_blocked
        for key, pfd in list(pinned.items()):
            pid_k, ticks_k = key
            if _is_always_ready_mock_fd(pfd):
                exited = current_procs.get(pid_k) != ticks_k
                poll_err = None
            else:
                exited, poll_err = _pidfd_poll_exited(pfd, poll_fn=pidfd_poll)
            if poll_err is not None:
                if not warned_blocked:
                    warned_blocked = True
                    _log_stderr(f"private desktop: pidfd poll warning: {poll_err}")
                if require_pidfd:
                    signal_failed = True
            if exited:
                confirmed_exited.add(key)
                pinned.pop(key, None)
                try:
                    os.close(pfd)
                except OSError:
                    pass

    def _pin_and_verify_orphan(pid: int, ticks: bytes) -> int | None:
        nonlocal signal_failed, warned_blocked
        key = (pid, ticks)
        if key in confirmed_exited:
            return None
        existing = pinned.get(key)
        if existing is not None:
            return existing
        try:
            fd = open_fn(pid, 0)
        except ProcessLookupError:
            return None
        except OSError as err:
            if err.errno in (errno.ESRCH, errno.ENOENT):
                return None
            raise
        try:
            try:
                os.set_inheritable(fd, False)
            except OSError:
                pass
            inc = _verify_pid_incarnation(
                pid, ticks, uid=my_uid, proc_root=proc_root, strict=require_pidfd
            )
            if inc is not True:
                os.close(fd)
                return None
            if real_proc:
                exited_now, poll_err = _pidfd_poll_exited(fd, poll_fn=pidfd_poll)
                if poll_err is not None:
                    if not warned_blocked:
                        warned_blocked = True
                        _log_stderr(f"private desktop: pidfd poll warning: {poll_err}")
                    if require_pidfd:
                        signal_failed = True
                if exited_now:
                    confirmed_exited.add(key)
                    os.close(fd)
                    return None
            pinned[key] = fd
            return fd
        except BaseException:
            try:
                os.close(fd)
            except OSError:
                pass
            raise

    def _deliver_to_pinned(key: tuple[int, bytes], pfd: int, sig: int) -> bool:
        try:
            send_fn(pfd, sig)
            return True
        except ProcessLookupError:
            confirmed_exited.add(key)
            pinned.pop(key, None)
            try:
                os.close(pfd)
            except OSError:
                pass
            return False
        except OSError as err:
            if err.errno == errno.ESRCH:
                confirmed_exited.add(key)
                pinned.pop(key, None)
                try:
                    os.close(pfd)
                except OSError:
                    pass
                return False
            raise

    def _finalize(ok: bool) -> bool:
        if require_pidfd and (scan_errors or signal_failed):
            if scan_errors:
                _log_stderr(f"private desktop: orphan inspection failed: {scan_errors[0]}")
            return False
        return ok

    # Require at least two consecutive empty scans AND zero live retained `pidfd`s separated by a
    # brief settle interval so neither mid-scan forks nor post-match `PR_SET_DUMPABLE=0` processes
    # can survive teardown.
    try:
        while True:
            procs = do_scan()
            for pid, ticks in procs.items():
                key = (pid, ticks)
                if key in termed:
                    continue
                try:
                    pfd = _pin_and_verify_orphan(pid, ticks)
                    if pfd is not None:
                        if _deliver_to_pinned(key, pfd, signal.SIGTERM):
                            termed.add(key)
                except (OSError, _ProcInspectError) as error:
                    if (
                        not require_pidfd
                        and isinstance(error, OSError)
                        and error.errno == errno.ENOSYS
                    ):
                        _log_stderr(
                            "private desktop: pidfd blocked by kernel/sandbox; skipping detached orphan sweep"
                        )
                        return True
                    if not warned_blocked:
                        warned_blocked = True
                        _log_stderr(f"private desktop: pidfd signal warning: {error}")
                    if require_pidfd:
                        signal_failed = True
            _prune_exited_pinned(procs)
            if not procs and not pinned:
                consecutive_empty += 1
                if consecutive_empty >= 2:
                    return _finalize(True)
            else:
                consecutive_empty = 0
            if time.monotonic() >= term_deadline:
                break
            sleep_s = (
                0.03
                if (not procs and not pinned)
                else min(0.08, max(0.01, term_deadline - time.monotonic()))
            )
            time.sleep(min(sleep_s, max(0.005, term_deadline - time.monotonic())))

        consecutive_empty = 0
        for attempt in range(2):
            if attempt > 0 and time.monotonic() >= hard_deadline:
                break
            procs = do_scan()
            for pid, ticks in procs.items():
                try:
                    _pin_and_verify_orphan(pid, ticks)
                except (OSError, _ProcInspectError) as error:
                    if not warned_blocked:
                        warned_blocked = True
                        _log_stderr(f"private desktop: pidfd kill warning: {error}")
                    if require_pidfd:
                        signal_failed = True
            _prune_exited_pinned(procs)
            if not procs and not pinned:
                consecutive_empty += 1
                if consecutive_empty >= 2:
                    return _finalize(True)
            else:
                consecutive_empty = 0
                for key, pfd in list(pinned.items()):
                    try:
                        _deliver_to_pinned(key, pfd, signal.SIGKILL)
                    except (OSError, _ProcInspectError) as error:
                        if not warned_blocked:
                            warned_blocked = True
                            _log_stderr(f"private desktop: pidfd kill warning: {error}")
                        if require_pidfd:
                            signal_failed = True
                if any(_is_always_ready_mock_fd(pfd) for pfd in pinned.values()):
                    procs = do_scan()
                _prune_exited_pinned(procs)
            if attempt == 0 and time.monotonic() + 0.03 < hard_deadline:
                time.sleep(min(0.05, max(0.01, hard_deadline - time.monotonic())))

        # Allow freshly SIGKILLed processes time within the caller's hard deadline budget to
        # report `POLLIN` on retained `pidfd`s and leave `/proc` (always performing an immediate
        # exit poll even if `hard_deadline` has already elapsed).
        wait_until = min(hard_deadline, time.monotonic() + 0.35)
        consecutive_empty = 0
        remaining: dict[int, bytes] = {}
        while True:
            remaining = do_scan()
            for pid, ticks in remaining.items():
                if (pid, ticks) not in pinned:
                    try:
                        pfd = _pin_and_verify_orphan(pid, ticks)
                        if pfd is not None:
                            _deliver_to_pinned((pid, ticks), pfd, signal.SIGKILL)
                    except (OSError, _ProcInspectError):
                        if require_pidfd:
                            signal_failed = True
            _prune_exited_pinned(remaining)
            if not remaining and not pinned:
                consecutive_empty += 1
                if consecutive_empty >= 2:
                    return _finalize(True)
            else:
                consecutive_empty = 0
            if time.monotonic() >= wait_until:
                break
            time.sleep(min(0.02, max(0.005, wait_until - time.monotonic())))
    except (OSError, _ProcInspectError) as error:
        _log_stderr(f"private desktop: orphan scan failed: {error}")
        return not require_pidfd
    finally:
        live_left = len(pinned)
        _close_all_pinned()

    if remaining or live_left:
        total_left = max(len(remaining), live_left)
        _log_stderr(f"private desktop: {total_left} detached process(es) survived teardown")
        return False
    return _finalize(True)
