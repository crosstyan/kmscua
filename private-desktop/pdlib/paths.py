import errno
import fcntl
import os
import re
import secrets
import socket
import stat
import struct
import sys
from dataclasses import dataclass
from pathlib import Path

MAX_UNIX_PATH = 107
MAX_XDG_RUNTIME_BASE = MAX_UNIX_PATH - len(f"/cua-{'0' * 16}/sway-ipc.4294967295.4194304.sock")
SAFE_PATH_RE = re.compile(r"^[A-Za-z0-9_./-]+$")
O_PATH = getattr(os, "O_PATH", 0o10000000)
PEERCRED_STRUCT = struct.Struct("3i")
SYSTEM_TOP_DIRS = frozenset({"usr", "lib", "lib64", "bin", "sbin", "opt", "etc"})


def _log(msg: str) -> None:
    try:
        print(msg, file=sys.stderr)
    except OSError:
        pass


def is_system_install_path(path: Path) -> bool:
    return len(path.parts) >= 2 and path.parts[0] == "/" and path.parts[1] in SYSTEM_TOP_DIRS


def check_unix_path(path: Path) -> bytes:
    raw = os.fsencode(path)
    if b"\0" in raw or not (1 <= len(raw) <= MAX_UNIX_PATH):
        raise ValueError(f"Unix socket path exceeds {MAX_UNIX_PATH} bytes: {path}")
    return raw


def normalize_no_resolve(raw_path: Path) -> Path:
    text = os.fspath(raw_path)
    if not text or "\0" in text:
        raise ValueError("invalid empty or NUL path")
    if ".." in Path(text).parts:
        raise ValueError(f"dot-dot traversal refused in path: {raw_path}")
    return Path(os.path.abspath(text))


def validate_ancestors(
    path: Path,
    uid: int,
    *,
    allow_missing_leaf: bool = False,
    check_leaf_perms: bool = False,
    non_writable_leaf: bool = False,
) -> None:
    if not path.is_absolute():
        raise ValueError(f"expected an absolute path: {path}")
    rst = os.lstat("/")
    if stat.S_ISLNK(rst.st_mode) or not stat.S_ISDIR(rst.st_mode) or rst.st_uid not in (0, uid) or ((rst.st_mode & 0o022) and not (rst.st_mode & stat.S_ISVTX)):
        raise ValueError("untrusted or writable non-sticky filesystem root")
    cur, parts = Path("/"), path.parts[1:]
    for idx, part in enumerate(parts):
        cur = cur / part
        is_leaf = idx == len(parts) - 1
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            if is_leaf and allow_missing_leaf:
                return
            raise
        if stat.S_ISLNK(st.st_mode):
            raise ValueError(f"symlink component refused in path: {cur}")
        if not stat.S_ISDIR(st.st_mode):
            raise ValueError(f"expected a directory at {cur}" if is_leaf else f"non-directory ancestor: {cur}")
        if not is_leaf or check_leaf_perms or non_writable_leaf:
            if st.st_uid not in (0, uid):
                raise ValueError(f"untrusted owner on {cur}")
            if is_leaf and non_writable_leaf:
                if st.st_mode & 0o022:
                    raise ValueError(f"writable directory refused: {cur}")
            elif (st.st_mode & 0o022) and not (st.st_mode & stat.S_ISVTX):
                raise ValueError(f"writable non-sticky ancestor refused: {cur}")


def _rmtree_fd(dir_fd: int) -> None:
    try:
        os.fchmod(dir_fd, 0o700)
    except OSError:
        pass
    dup_fd = os.dup(dir_fd)
    try:
        with os.scandir(dup_fd) as it:
            names = [e.name for e in it]
    finally:
        os.close(dup_fd)
    for name in names:
        try:
            st = os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
        except FileNotFoundError:
            continue
        if stat.S_ISDIR(st.st_mode):
            cfd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=dir_fd)
            try:
                _rmtree_fd(cfd)
            finally:
                os.close(cfd)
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
    try:
        validate_ancestors(path, os.getuid(), allow_missing_leaf=True)
    except FileNotFoundError:
        return True
    except ValueError:
        _log(f"private desktop: leaving replaced {label} ancestor untouched: {path}")
        return False
    except OSError as err:
        if err.errno in (errno.ENOENT, errno.ENOTDIR):
            return True
        raise
    try:
        pfd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    except OSError as err:
        if err.errno == errno.ENOENT:
            return True
        if err.errno in (errno.ELOOP, errno.ENOTDIR):
            _log(f"private desktop: leaving replaced {label} parent untouched: {path}")
            return False
        raise
    try:
        try:
            st = os.stat(path.name, dir_fd=pfd, follow_symlinks=False)
        except FileNotFoundError:
            return True
        if not stat.S_ISDIR(st.st_mode) or (st.st_dev, st.st_ino) != (dev, ino):
            _log(f"private desktop: leaving replaced {label} untouched: {path}")
            return False
        try:
            os.rmdir(path.name, dir_fd=pfd)
            return True
        except OSError as err:
            if err.errno == errno.ENOENT:
                return True
            if err.errno in (errno.ENOTEMPTY, errno.EEXIST):
                _log(f"private desktop: leaving non-empty {label} untouched: {path}")
                return False
            raise
    finally:
        os.close(pfd)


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
        except OSError as err:
            if err.errno in (errno.ENOENT, errno.ENOTDIR):
                return False
            raise
        return stat.S_ISDIR(st.st_mode) and (st.st_dev, st.st_ino) == (self.dev, self.ino)

    def close(self) -> None:
        if self.fd >= 0:
            fd, self.fd = self.fd, -1
            os.close(fd)

    def remove_tree_if_same(self) -> bool:
        try:
            if self.fd < 0:
                return True
            try:
                st = os.lstat(self.path)
            except OSError as err:
                if err.errno in (errno.ENOENT, errno.ENOTDIR):
                    return True
                raise
            if not stat.S_ISDIR(st.st_mode) or (st.st_dev, st.st_ino) != (self.dev, self.ino):
                _log(f"private desktop: leaving replaced runtime path untouched: {self.path}")
                return False
            _rmtree_fd(self.fd)
            return _rmdir_if_same_leaf(self.path, self.dev, self.ino, label="runtime path")
        finally:
            self.close()

    def remove_empty_if_created(self) -> bool:
        try:
            if self.created and self.locked and self.fd >= 0:
                return _rmdir_if_same_leaf(self.path, self.dev, self.ino, label="session directory")
            return True
        finally:
            self.close()


def _open_locked_child(
    parent_fd: int, leaf: str, full_path: Path, *, uid: int, created: bool, lock: bool, enforce_mode_0700: bool = False
) -> OwnedDir:
    created_id: tuple[int, int] | None = None
    fd = -1
    have_lock = lock_contended = False
    try:
        if created:
            cst = os.stat(leaf, dir_fd=parent_fd, follow_symlinks=False)
            if stat.S_ISDIR(cst.st_mode) and cst.st_uid == uid:
                created_id = (cst.st_dev, cst.st_ino)
        try:
            fd = os.open(leaf, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=parent_fd)
        except OSError as err:
            raise ValueError(f"cannot open session directory {full_path}: {err}") from err
        st = os.fstat(fd)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid or (not enforce_mode_0700 and (st.st_mode & 0o077)):
            raise ValueError("session directory must be owned by you with mode 0700")
        if created and (created_id is None or (st.st_dev, st.st_ino) != created_id):
            raise ValueError("session directory changed during open")
        if lock:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                have_lock = True
            except OSError as err:
                if isinstance(err, BlockingIOError) or err.errno in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EACCES):
                    lock_contended = True
                    raise RuntimeError(f"session directory already in use: {full_path}") from err
                raise
        if enforce_mode_0700:
            os.fchmod(fd, 0o700)
            st = os.fstat(fd)
            if st.st_mode & 0o077:
                raise RuntimeError(f"directory mode not 0700: {full_path}")
        lst = os.stat(leaf, dir_fd=parent_fd, follow_symlinks=False)
        if (lst.st_dev, lst.st_ino) != (st.st_dev, st.st_ino):
            raise ValueError("session directory changed during open")
        ret_fd, fd = fd, -1
        return OwnedDir(path=full_path, fd=ret_fd, dev=st.st_dev, ino=st.st_ino, created=created and have_lock, locked=have_lock)
    except BaseException:
        if created and not lock_contended and created_id is not None:
            try:
                cur = os.stat(leaf, dir_fd=parent_fd, follow_symlinks=False)
                if stat.S_ISDIR(cur.st_mode) and cur.st_uid == uid and (cur.st_dev, cur.st_ino) == created_id:
                    os.rmdir(leaf, dir_fd=parent_fd)
            except OSError:
                pass
        if fd >= 0:
            os.close(fd)
        raise


def open_session_dir(raw_path: Path, *, create: bool = False, lock: bool = False, check_sockets: bool = True) -> OwnedDir:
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
    parent_fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        created = False
        if create:
            try:
                os.mkdir(path.name, 0o700, dir_fd=parent_fd)
                created = True
            except FileExistsError:
                pass
        return _open_locked_child(parent_fd, path.name, path, uid=uid, created=created, lock=lock)
    finally:
        os.close(parent_fd)


def _allocate_locked_dir(base: Path, prefix: str, *, check_sockets: bool = False) -> OwnedDir:
    uid = os.getuid()
    os.umask(0o077)
    validate_ancestors(base, uid, check_leaf_perms=True)
    base_fd = os.open(base, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        bst = os.fstat(base_fd)
        if not stat.S_ISDIR(bst.st_mode) or bst.st_uid not in (0, uid) or ((bst.st_mode & 0o022) and not (bst.st_mode & stat.S_ISVTX)):
            raise ValueError(f"untrusted or writable non-sticky allocation base: {base}")
        for _ in range(32):
            leaf = f"{prefix}{secrets.token_hex(8)}"
            cand = base / leaf
            if not SAFE_PATH_RE.fullmatch(str(cand)) or ".." in cand.parts:
                raise ValueError(f"unsafe generated path: {cand}")
            if check_sockets:
                check_unix_path(cand / "control.sock")
                check_unix_path(cand / "preview.sock")
            try:
                os.mkdir(leaf, 0o700, dir_fd=base_fd)
            except FileExistsError:
                continue
            return _open_locked_child(base_fd, leaf, cand, uid=uid, created=True, lock=True, enforce_mode_0700=True)
        raise RuntimeError(f"unable to allocate unique directory under {base}")
    finally:
        os.close(base_fd)


def _usable_xdg_runtime_base() -> Path | None:
    raw = os.environ.get("XDG_RUNTIME_DIR")
    if not raw:
        return None
    uid = os.getuid()
    try:
        base = Path(raw)
        if "\0" in raw or ".." in base.parts or not base.is_absolute() or not SAFE_PATH_RE.fullmatch(str(base)):
            raise ValueError("unsafe or relative path")
        if len(os.fsencode(base)) > MAX_XDG_RUNTIME_BASE:
            raise ValueError("path too long for private Wayland/Sway sockets")
        validate_ancestors(base, uid, check_leaf_perms=True)
        st = os.lstat(base)
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != uid or (st.st_mode & 0o077):
            raise ValueError("must be mode 0700 owned by current UID")
        return base
    except (OSError, ValueError) as reason:
        _log(f"private desktop: ignoring XDG_RUNTIME_DIR ({reason}); falling back to /tmp")
        return None


def allocate_lazy_session_dir() -> OwnedDir:
    bases: list[Path] = []
    if (xdg := _usable_xdg_runtime_base()) is not None:
        sample = xdg / f"cua-s-{'0' * 16}"
        if len(os.fsencode(sample / "control.sock")) <= MAX_UNIX_PATH and len(os.fsencode(sample / "preview.sock")) <= MAX_UNIX_PATH:
            bases.append(xdg)
    bases.append(Path("/tmp"))
    last_err: BaseException | None = None
    for base in bases:
        try:
            return _allocate_locked_dir(base, "cua-s-", check_sockets=True)
        except (OSError, ValueError, RuntimeError) as err:
            last_err = err
    raise RuntimeError(f"unable to allocate lazy private session directory: {last_err}")


def allocate_runtime_and_home() -> tuple[OwnedDir, OwnedDir]:
    runtime: OwnedDir | None = None
    if (xdg := _usable_xdg_runtime_base()) is not None:
        try:
            runtime = _allocate_locked_dir(xdg, "cua-")
        except (OSError, ValueError, RuntimeError) as reason:
            _log(f"private desktop: XDG_RUNTIME_DIR unusable ({reason}); falling back to /tmp")
    if runtime is None:
        runtime = _allocate_locked_dir(Path("/tmp"), "cua-rt-")
    try:
        check_unix_path(runtime.path / "sway-ipc.4294967295.4194304.sock")
        return runtime, _allocate_locked_dir(Path("/tmp"), "cua-home-")
    except BaseException:
        runtime.remove_tree_if_same()
        raise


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
        return stat.S_ISSOCK(cur.st_mode) and cur.st_uid == self.uid and (cur.st_dev, cur.st_ino) == (self.dev, self.ino)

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
            _log(f"private desktop: leaving replaced socket untouched: {self.path}")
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
            peer_pid, peer_uid, _ = PEERCRED_STRUCT.unpack(client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, PEERCRED_STRUCT.size))
            if peer_uid != self.uid:
                raise RuntimeError("private socket peer UID mismatch")
            self.require_match()
            return client, peer_pid
        except BaseException:
            client.close()
            raise


def bind_pinned_socket(owner_dir: OwnedDir, name: str, *, sock_type: int = socket.SOCK_STREAM) -> tuple[socket.socket, PinnedSocket]:
    uid, full_path = os.getuid(), owner_dir.path / name
    check_unix_path(full_path)
    try:
        os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
    except FileNotFoundError:
        pass
    else:
        raise RuntimeError(f"refusing existing entry at {full_path}; choose a fresh session directory")
    listener = socket.socket(socket.AF_UNIX, sock_type)
    keep = bound = False
    pin_fd = -1
    bound_id: tuple[int, int] | None = None
    try:
        try:
            listener.bind(str(full_path))
            bound = True
        except OSError as err:
            if err.errno == errno.EADDRINUSE:
                raise RuntimeError(f"refusing existing entry at {full_path}; choose a fresh session directory") from err
            raise
        pin_fd = os.open(name, O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=owner_dir.fd)
        st = os.fstat(pin_fd)
        if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid:
            raise RuntimeError(f"bound entry is not an owned Unix socket: {full_path}")
        bound_id = (st.st_dev, st.st_ino)
        os.chmod(name, 0o600, dir_fd=owner_dir.fd, follow_symlinks=False)
        cur = os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
        if not stat.S_ISSOCK(cur.st_mode) or cur.st_uid != uid or (cur.st_dev, cur.st_ino) != bound_id:
            raise RuntimeError(f"bound socket replaced during chmod: {full_path}")
        ret_fd, pin_fd, keep = pin_fd, -1, True
        return listener, PinnedSocket(owner_dir=owner_dir, name=name, fd=ret_fd, dev=bound_id[0], ino=bound_id[1], uid=uid)
    except BaseException:
        if bound and owner_dir.fd >= 0 and bound_id is not None:
            try:
                cur = os.stat(name, dir_fd=owner_dir.fd, follow_symlinks=False)
                if stat.S_ISSOCK(cur.st_mode) and cur.st_uid == uid and (cur.st_dev, cur.st_ino) == bound_id:
                    os.unlink(name, dir_fd=owner_dir.fd)
            except OSError:
                pass
        raise
    finally:
        if pin_fd >= 0:
            os.close(pin_fd)
        if not keep:
            listener.close()


def open_pinned_socket(owner_dir: OwnedDir, name: str) -> PinnedSocket:
    uid, full_path = os.getuid(), owner_dir.path / name
    check_unix_path(full_path)
    pin_fd = os.open(name, O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=owner_dir.fd)
    try:
        st = os.fstat(pin_fd)
        if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid:
            raise ValueError(f"expected your own Unix socket at {full_path}")
    except BaseException:
        os.close(pin_fd)
        raise
    return PinnedSocket(owner_dir=owner_dir, name=name, fd=pin_fd, dev=st.st_dev, ino=st.st_ino, uid=uid)


def _check_owner(st: os.stat_result, path: Path, *, uid: int, require_root: bool) -> None:
    if (require_root and st.st_uid != 0) or (not require_root and st.st_uid not in (0, uid)):
        raise ValueError(f"untrusted ownership on {path}")


def _validate_deps_parent(deps_parent: Path, my_uid: int) -> bool | None:
    helper_root = deps_parent.parent
    validate_ancestors(helper_root, my_uid, non_writable_leaf=True)
    hst = os.lstat(helper_root)
    req_root = is_system_install_path(helper_root) or (my_uid != 0 and hst.st_uid == 0)
    _check_owner(hst, helper_root, uid=my_uid, require_root=req_root)
    try:
        pst = os.lstat(deps_parent)
    except FileNotFoundError:
        return None
    if stat.S_ISLNK(pst.st_mode) or not stat.S_ISDIR(pst.st_mode) or (pst.st_mode & 0o022):
        raise ValueError(f"unsafe or writable .deps directory: {deps_parent}")
    req_root = req_root or (my_uid != 0 and pst.st_uid == 0)
    _check_owner(pst, deps_parent, uid=my_uid, require_root=req_root)
    return req_root


def _validate_deps_subtree(sub_path: Path, *, uid: int, require_root: bool) -> None:
    rst = os.lstat(sub_path)
    visited, stack = {(rst.st_dev, rst.st_ino)}, [sub_path]
    while stack:
        with os.scandir(stack.pop()) as it:
            entries = list(it)
        for entry in entries:
            ep = Path(entry.path)
            est = os.lstat(ep)
            _check_owner(est, ep, uid=uid, require_root=require_root)
            if stat.S_ISLNK(est.st_mode):
                target = Path(os.path.realpath(ep))
                try:
                    tst = os.lstat(target)
                except OSError as err:
                    raise ValueError(f"broken symlink in .deps: {ep}") from err
                if stat.S_ISLNK(tst.st_mode) or not (stat.S_ISREG(tst.st_mode) or stat.S_ISDIR(tst.st_mode)) or (tst.st_mode & 0o022):
                    raise ValueError(f"unsafe or writable symlink target in .deps: {ep}")
                if target.parent != Path("/"):
                    validate_ancestors(target.parent, uid, non_writable_leaf=True)
                    _check_owner(os.lstat(target.parent), target.parent, uid=uid, require_root=require_root)
                _check_owner(tst, target, uid=uid, require_root=require_root)
                if stat.S_ISDIR(tst.st_mode) and (tst.st_dev, tst.st_ino) not in visited:
                    visited.add((tst.st_dev, tst.st_ino))
                    stack.append(target)
            elif stat.S_ISDIR(est.st_mode) or stat.S_ISREG(est.st_mode):
                if est.st_mode & 0o022:
                    raise ValueError(f"writable entry refused in .deps: {ep}")
                if stat.S_ISDIR(est.st_mode) and (est.st_dev, est.st_ino) not in visited:
                    visited.add((est.st_dev, est.st_ino))
                    stack.append(ep)
            else:
                raise ValueError(f"unexpected special file in .deps: {ep}")


def validate_local_deps_usr(local_deps: Path | None, *, uid: int | None = None) -> Path | None:
    if local_deps is None:
        return None
    my_uid = os.getuid() if uid is None else uid
    req_root = _validate_deps_parent(local_deps.parent, my_uid)
    if req_root is None:
        return None
    try:
        ust = os.lstat(local_deps)
    except FileNotFoundError:
        return None
    _check_owner(ust, local_deps, uid=my_uid, require_root=req_root)
    if not (stat.S_ISLNK(ust.st_mode) or stat.S_ISDIR(ust.st_mode)):
        raise ValueError(f"expected directory or symlink at {local_deps}")
    real_usr = Path(os.path.realpath(local_deps))
    if any(ch in str(real_usr) for ch in (":", ";", "$")) or any(ord(c) < 32 or ord(c) == 127 for c in str(real_usr)):
        raise ValueError(f"unsafe characters in canonical .deps/usr path: {real_usr}")
    try:
        validate_ancestors(real_usr, my_uid, non_writable_leaf=True)
        _check_owner(os.lstat(real_usr), real_usr, uid=my_uid, require_root=req_root)
    except FileNotFoundError as err:
        raise ValueError(f"broken .deps/usr target: {local_deps}") from err
    for sub in ("bin", "lib"):
        sp = real_usr / sub
        try:
            sst = os.lstat(sp)
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(sst.st_mode) or not stat.S_ISDIR(sst.st_mode) or (sst.st_mode & 0o022):
            raise ValueError(f"unsafe .deps/usr/{sub} entry: {sp}")
        _check_owner(sst, sp, uid=my_uid, require_root=req_root)
        _validate_deps_subtree(sp, uid=my_uid, require_root=req_root)
    return real_usr


def validate_tablet_preload(helper: Path, *, uid: int | None = None) -> Path:
    my_uid = os.getuid() if uid is None else uid
    req_root = _validate_deps_parent(helper.parent, my_uid)
    if req_root is None:
        raise ValueError("run private-desktop/build-tablet before using --tablet")
    try:
        hst = os.lstat(helper)
    except FileNotFoundError as err:
        raise ValueError("run private-desktop/build-tablet before using --tablet") from err
    if stat.S_ISLNK(hst.st_mode) or not stat.S_ISREG(hst.st_mode) or (hst.st_mode & 0o022):
        raise ValueError(f"tablet preload helper must be a non-writable regular file: {helper}")
    _check_owner(hst, helper, uid=my_uid, require_root=req_root)
    return helper
