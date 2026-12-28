import os
import stat
import sys
import types

_MAX_MODULE_BYTES = 2 << 20


def _is_valid_mod_name(name: str) -> bool:
    return (
        bool(name)
        and name.isascii()
        and (name[0].islower() or name[0] == "_")
        and all(c.islower() or c.isdigit() or c == "_" for c in name)
    )


def _trusted_sys_entry(entry: str, *, helper_dir: str, uid: int, base_prefixes: tuple[str, ...], allow_site: bool) -> str | None:
    if not entry or not entry.startswith("/"):
        return None
    real = os.path.realpath(entry)
    if real == helper_dir or real.startswith(helper_dir + "/"):
        return None
    if not any(real == bp or real.startswith(bp + "/") for bp in base_prefixes):
        return None
    segs = [s for s in real.split("/") if s]
    if not allow_site and any(s in ("site-packages", "dist-packages") for s in segs):
        return None
    cur = "/"
    for idx, part in enumerate(segs):
        cur = os.path.join(cur, part)
        try:
            st = os.lstat(cur)
        except OSError:
            return None
        if stat.S_ISLNK(st.st_mode) or st.st_uid not in (0, uid):
            return None
        if (st.st_mode & 0o022) and (idx == len(segs) - 1 or not (st.st_mode & stat.S_ISVTX)):
            return None
    return real


def load_source_module(path: str, full_name: str, *, package: str, require_root: bool, uid: int) -> types.ModuleType:
    """Load an exact `.py` file by `O_NOFOLLOW | O_NONBLOCK` FD without touching `sys.path`."""
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or (st.st_mode & 0o022):
            raise RuntimeError(f"untrusted or writable private-desktop module: {path}")
        if (require_root and st.st_uid != 0) or (not require_root and st.st_uid not in (0, uid)):
            raise RuntimeError(f"untrusted owner on private-desktop module: {path}")
        chunks = bytearray()
        while len(chunks) <= _MAX_MODULE_BYTES:
            part = os.read(fd, min(65536, _MAX_MODULE_BYTES + 1 - len(chunks)))
            if not part:
                break
            chunks.extend(part)
        if len(chunks) > _MAX_MODULE_BYTES:
            raise RuntimeError(f"oversized private-desktop module: {path}")
    finally:
        os.close(fd)
    mod = types.ModuleType(full_name)
    mod.__file__, mod.__package__ = path, package
    prev = sys.modules.get(full_name)
    sys.modules[full_name] = mod
    try:
        exec(compile(bytes(chunks), path, "exec", dont_inherit=True), mod.__dict__)
    except BaseException:
        if prev is None:
            sys.modules.pop(full_name, None)
        else:
            sys.modules[full_name] = prev
        raise
    return mod


def bootstrap(
    helper_dir: str,
    *,
    require_root: bool,
    allow_system_site: bool = False,
    modules: tuple[str, ...] = ("paths",),
    load_legacy: tuple[str, ...] = (),
) -> str:
    sys.dont_write_bytecode = True
    uid = os.getuid()
    extra = ("/usr/lib/python3/dist-packages", "/usr/lib64/python3/dist-packages") if allow_system_site else ()
    base_prefixes = tuple(sorted({p.rstrip("/") for p in (os.path.realpath(sys.base_prefix), os.path.realpath(sys.base_exec_prefix), *extra) if p.startswith("/")}))
    cleaned: list[str] = []
    for item in sys.path:
        real = _trusted_sys_entry(item, helper_dir=helper_dir, uid=uid, base_prefixes=base_prefixes, allow_site=allow_system_site)
        if real is not None and real not in cleaned:
            cleaned.append(real)
    sys.path[:] = cleaned

    pdlib_dir = os.path.join(helper_dir, "pdlib")
    pkg = types.ModuleType("pdlib")
    pkg.__file__, pkg.__path__, pkg.__package__ = os.path.join(pdlib_dir, "__init__.py"), [], "pdlib"
    sys.modules["pdlib"] = pkg
    sys.modules["pdlib.bootstrap"] = pkg.bootstrap = sys.modules[__name__]

    for name in modules:
        if not _is_valid_mod_name(name):
            raise ValueError(f"invalid pdlib module name: {name!r}")
        setattr(pkg, name, load_source_module(os.path.join(pdlib_dir, f"{name}.py"), f"pdlib.{name}", package="pdlib", require_root=require_root, uid=uid))

    if load_legacy:
        if "pdlib.server" in sys.modules:
            alias = types.ModuleType("session")
            alias.connect_unix_interruptible = sys.modules["pdlib.server"].connect_unix_interruptible
            sys.modules["session"] = alias
        for name in load_legacy:
            if not _is_valid_mod_name(name):
                raise ValueError(f"invalid helper module name: {name!r}")
            load_source_module(os.path.join(helper_dir, f"{name}.py"), name, package="", require_root=require_root, uid=uid)
    return helper_dir
