import errno
import json
import os
import re
import secrets
import stat
import struct
import subprocess
import sys
from pathlib import Path

from pdlib.paths import (
    OwnedDir,
    SAFE_PATH_RE,
    check_unix_path,
    is_system_install_path,
    open_session_dir,
    validate_ancestors,
    validate_local_deps_usr,
)

MAX_APP_ENV_BYTES = 4096
APP_ID_RE = re.compile(r"^[0-9a-f]{32}$")
DISPLAY_RE = re.compile(r"^:[0-9]+$")
MEM_SIZE_RE = re.compile(r"^([1-9][0-9]*)([MG])$")
MAX_MEM_LIMIT_BYTES = 1024 << 30
REQUIRED_APP_ENV_KEYS = frozenset({"v", "id", "runtime", "home", "wayland", "sway", "dbus", "display", "scope"})
GUEST_BASE_ENV = ("PATH", "USER", "LANG", "LC_ALL", "TZ")


def new_app_id() -> str:
    return secrets.token_hex(16)


def parse_memory_limit(raw: str, *, allow_zero: bool = False) -> tuple[str, int]:
    if not isinstance(raw, str):
        raise ValueError("expected memory size string")
    if allow_zero and raw == "0":
        return "0", 0
    m = MEM_SIZE_RE.fullmatch(raw)
    if not m:
        raise ValueError(f"invalid memory limit {raw!r} (expected {'0 or ' if allow_zero else ''}positive integer with M or G)")
    total = int(m.group(1)) * ((1 << 20) if m.group(2) == "M" else (1 << 30))
    if not (0 < total <= MAX_MEM_LIMIT_BYTES):
        raise ValueError(f"memory limit out of range: {raw!r}")
    return f"{int(m.group(1))}{m.group(2)}", total


def raise_oom_score_adj(target: int = 300) -> None:
    try:
        p = Path("/proc/self/oom_score_adj")
        if int(p.read_text().strip()) < target:
            p.write_text(f"{target}\n")
    except (OSError, ValueError):
        pass


def _validate_dir_field(value: object, field: str) -> Path:
    if not isinstance(value, str) or not value or not SAFE_PATH_RE.fullmatch(value) or not Path(value).is_absolute() or ".." in Path(value).parts:
        raise ValueError(f"invalid app-env {field}")
    owned = open_session_dir(Path(value), create=False, lock=False, check_sockets=False)
    owned.close()
    return owned.path


def _validate_sock_name(rt: OwnedDir, value: object, field: str, uid: int) -> str:
    if not isinstance(value, str) or not value or "/" in value or "\0" in value or value in (".", ".."):
        raise ValueError(f"invalid app-env {field} basename")
    check_unix_path(rt.path / value)
    try:
        st = os.stat(value, dir_fd=rt.fd, follow_symlinks=False)
    except OSError as err:
        raise ValueError(f"missing private socket for {field}: {err}") from err
    if not stat.S_ISSOCK(st.st_mode) or st.st_uid != uid:
        raise ValueError(f"expected owned Unix socket for {field}")
    return value


def validate_app_env(raw: bytes) -> dict:
    if not raw or len(raw) > MAX_APP_ENV_BYTES:
        raise ValueError("invalid or oversized app-env response")
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise ValueError(f"malformed app-env JSON: {err}") from err
    if not isinstance(data, dict) or type(data.get("v")) is not int or data["v"] != 1:
        raise ValueError("unsupported app-env version")
    if missing := REQUIRED_APP_ENV_KEYS - data.keys():
        raise ValueError(f"incomplete app-env response missing keys: {sorted(missing)}")
    app_id = data["id"]
    if not isinstance(app_id, str) or not APP_ID_RE.fullmatch(app_id):
        raise ValueError("invalid app-env id")
    uid = os.getuid()
    runtime_path = _validate_dir_field(data["runtime"], "runtime")
    home_path = _validate_dir_field(data["home"], "home")
    rt_dir = open_session_dir(runtime_path, create=False, lock=False, check_sockets=False)
    try:
        wayland = _validate_sock_name(rt_dir, data["wayland"], "wayland", uid)
        sway = _validate_sock_name(rt_dir, data["sway"], "sway", uid)
        dbus = _validate_sock_name(rt_dir, data["dbus"], "dbus", uid)
    finally:
        rt_dir.close()
    display, scope = data["display"], data["scope"]
    if display is not None and (not isinstance(display, str) or not DISPLAY_RE.fullmatch(display)):
        raise ValueError("invalid app-env display")
    if scope is not None and (not isinstance(scope, str) or scope != f"cua-{app_id}.scope"):
        raise ValueError("invalid app-env scope")
    return {"v": 1, "id": app_id, "runtime": runtime_path, "home": home_path, "wayland": wayland, "sway": sway, "dbus": dbus, "display": display, "scope": scope}


def build_guest_env(
    *, runtime: Path, home: Path, local_deps: Path | None, dbus_name: str = "bus",
    wayland_path: Path | None = None, sway_path: Path | None = None, display: str | None = None,
    app_id: str | None = None, base_env: dict[str, str] | None = None,
) -> dict[str, str]:
    deps = validate_local_deps_usr(local_deps)
    src = os.environ if base_env is None else base_env
    env = {k: src[k] for k in GUEST_BASE_ENV if k in src}
    env.update(
        HOME=str(home), XDG_RUNTIME_DIR=str(runtime), XDG_SESSION_TYPE="wayland",
        DBUS_SESSION_BUS_ADDRESS=f"unix:path={runtime / dbus_name}", GTK_USE_PORTAL="0",
        GDK_BACKEND="wayland", QT_QPA_PLATFORM="wayland", MOZ_ENABLE_WAYLAND="1",
        GSK_RENDERER="cairo", GTK_A11Y="none", WLR_BACKENDS="headless",
        WLR_RENDERER="pixman", WLR_HEADLESS_OUTPUTS="1", WLR_LIBINPUT_NO_DEVICES="1",
    )
    if deps is not None:
        env["PATH"] = f"{deps}/bin:{env['PATH']}" if env.get("PATH") else f"{deps}/bin"
        env["LD_LIBRARY_PATH"] = str(deps / "lib")
    if sway_path is not None:
        env["SWAYSOCK"] = str(sway_path)
    if wayland_path is not None:
        env["WAYLAND_DISPLAY"] = str(wayland_path)
    if display is not None:
        env["DISPLAY"] = display
        for k in ("GDK_BACKEND", "QT_QPA_PLATFORM", "MOZ_ENABLE_WAYLAND"):
            env.pop(k, None)
    if app_id is not None:
        env["KMSCUA_APP_ID"] = app_id
    return env


def validate_trusted_executable_file(raw_path: str | Path, *, uid: int, label: str) -> Path:
    real = Path(os.path.realpath(raw_path))
    if real.parent != Path("/"):
        validate_ancestors(real.parent, uid, non_writable_leaf=True)
    st = os.lstat(real)
    req_root = is_system_install_path(real)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        raise RuntimeError(f"expected regular file for {label}: {real}")
    if (req_root and st.st_uid != 0) or (not req_root and st.st_uid not in (0, uid)):
        raise RuntimeError(f"untrusted owner on {label}: {real}")
    if (st.st_mode & 0o022) != 0 or (st.st_mode & 0o111) == 0:
        raise RuntimeError(f"unsafe or non-executable mode on {label}: {real}")
    return real


def read_elf64_pt_interp(path: str | Path) -> str | None:
    try:
        with open(path, "rb") as f:
            sz, ehdr = os.fstat(f.fileno()).st_size, f.read(64)
            if sz < 64 or len(ehdr) != 64 or ehdr[:4] != b"\x7fELF" or ehdr[4] != 2 or ehdr[5] != 1:
                return None
            (phoff,) = struct.unpack_from("<Q", ehdr, 32)
            phent, phnum = struct.unpack_from("<HH", ehdr, 54)
            if phent < 56 or not (1 <= phnum <= 128) or phoff + phnum * phent > sz:
                return None
            for i in range(phnum):
                f.seek(phoff + i * phent)
                ph = f.read(phent)
                if len(ph) != phent:
                    return None
                ptype, _, poff, _, _, pfilesz = struct.unpack_from("<IIQQQQ", ph)
                if ptype == 3:
                    if not (2 <= pfilesz <= 4096) or poff + pfilesz > sz:
                        return None
                    f.seek(poff)
                    raw = f.read(pfilesz)
                    if len(raw) == pfilesz and raw.endswith(b"\0") and b"\0" not in raw[:-1]:
                        interp = os.fsdecode(raw[:-1])
                        return interp if interp.startswith("/") else None
                    return None
    except OSError:
        return None
    return None


def has_file_capabilities(real_exe: Path, *, require_cap_drop: bool = True) -> bool:
    reasons: list[str] = []
    if (getxattr := getattr(os, "getxattr", None)) is not None:
        try:
            return bool(getxattr(real_exe, "security.capability", follow_symlinks=False))
        except OSError as err:
            if err.errno in {errno.ENODATA, getattr(errno, "ENOATTR", errno.ENODATA), errno.EOPNOTSUPP}:
                return False
            if err.errno == errno.ENOSYS:
                reasons.append(f"getxattr ENOSYS ({err})")
            else:
                raise RuntimeError(f"cannot inspect security.capability on {real_exe}: {err}") from err
    if (listxattr := getattr(os, "listxattr", None)) is not None:
        try:
            return "security.capability" in listxattr(real_exe, follow_symlinks=False)
        except OSError as err:
            if err.errno == errno.EOPNOTSUPP:
                return False
            if err.errno == errno.ENOSYS:
                reasons.append(f"listxattr ENOSYS ({err})")
            else:
                raise RuntimeError(f"cannot list xattrs on {real_exe}: {err}") from err
    detail = ", ".join(reasons) or "xattr API unavailable"
    if require_cap_drop:
        raise RuntimeError(f"cannot verify absence of file capabilities on {real_exe} ({detail})")
    return False


def sway_launch_argv(sway_bin: str, *, env: dict[str, str] | None = None, uid: int | None = None, require_cap_drop: bool = True, runner=None) -> list[str]:
    """Validate `sway_bin`, drop file capabilities via `PT_INTERP --argv0 sway` when present,
    and always append `--unsupported-gpu` on both launch paths."""
    my_uid = os.getuid() if uid is None else uid
    real_sway = validate_trusted_executable_file(sway_bin, uid=my_uid, label="sway")
    if has_file_capabilities(real_sway, require_cap_drop=require_cap_drop):
        try:
            interp_raw = read_elf64_pt_interp(real_sway)
            if interp_raw is None:
                raise RuntimeError(f"cannot read ELF64 PT_INTERP for {real_sway}")
            real_interp = validate_trusted_executable_file(interp_raw, uid=my_uid, label="ELF loader")
            probe_env = {"PATH": "/usr/bin:/bin"} if env is None else {k: env[k] for k in ("PATH", "LD_LIBRARY_PATH", "LANG", "LC_ALL") if k in env}
            probe_cmd = [str(real_interp), "--argv0", "sway", str(real_sway), "--version"]
            try:
                if runner is not None:
                    runner(probe_cmd, env=probe_env, timeout=2.0)
                else:
                    subprocess.run(probe_cmd, env=probe_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=2.0, check=True)
            except subprocess.CalledProcessError as err:
                raise RuntimeError(f"loader {real_interp} lacks --argv0 required to drop caps on {real_sway}") from err
            return [str(real_interp), "--argv0", "sway", str(real_sway), "--unsupported-gpu"]
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as err:
            if require_cap_drop:
                raise
            try:
                print(f"private desktop: keeping file capabilities on {real_sway} ({err})", file=sys.stderr)
            except OSError:
                pass
    return [str(real_sway), "--unsupported-gpu"]
