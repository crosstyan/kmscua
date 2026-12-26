#!/bin/sh
set -eu

here="$(cd "$(dirname "$0")/.." && pwd)"
prefix="/usr/local"
prefix_explicit=0
private_only=0
with_tablet=0
user=""

usage() {
    cat <<'EOF'
usage: install.sh [--private-only] [--prefix /ABS/PREFIX] [--with-tablet] [USER]

Options:
  --private-only        Build and install only `cua` and private-desktop helpers
                        (skips cuad, libdrmtap submodule, kmscua group and systemd)
  --prefix /ABS/PREFIX  Installation prefix for --private-only (default: /usr/local)
  --with-tablet         Compile and install private-desktop/.deps/tablet.so
EOF
}

shell_quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --private-only)
            private_only=1
            shift
            ;;
        --with-tablet)
            with_tablet=1
            shift
            ;;
        --prefix)
            [ "$#" -ge 2 ] || { echo "install.sh: --prefix requires an argument" >&2; exit 2; }
            prefix="$2"
            prefix_explicit=1
            shift 2
            ;;
        --prefix=*)
            prefix="${1#--prefix=}"
            prefix_explicit=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --*)
            echo "install.sh: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
        *)
            [ -z "$user" ] || { echo "install.sh: unexpected extra argument: $1" >&2; exit 2; }
            user="$1"
            shift
            ;;
    esac
done

case "$prefix" in
    /*) ;;
    *)
        echo "install.sh: --prefix must be an absolute path: $prefix" >&2;
        exit 2
        ;;
esac
case "/$prefix/" in
    */../*)
        echo "install.sh: --prefix must not contain '..': $prefix" >&2;
        exit 2
        ;;
esac
# Collapse all repeated slashes (including leading `//`) and trailing slashes.
while [ "${prefix#*//}" != "$prefix" ]; do
    prefix="${prefix%%//*}/${prefix#*//}"
done
while [ "$prefix" != "/" ] && [ "${prefix%/}" != "$prefix" ]; do
    prefix="${prefix%/}"
done
if [ "$prefix" = "/" ]; then
    echo "install.sh: --prefix cannot be /" >&2
    exit 2
fi
if [ "$prefix_explicit" -eq 1 ] && [ "$prefix" != "/usr/local" ] && [ "$private_only" -eq 0 ]; then
    echo "install.sh: custom --prefix is only supported for unprivileged --private-only installs (cuad.service expects /usr/local/bin/cuad)" >&2
    exit 2
fi

if [ -z "$user" ]; then
    user="${SUDO_USER:-$(id -un)}"
fi

my_uid="$(id -u)"
if [ "$prefix_explicit" -eq 1 ] && [ "$prefix" != "/usr/local" ]; then
    if [ "$my_uid" -eq 0 ] || [ -n "${SUDO_USER:-}" ]; then
        echo "install.sh: custom --prefix is only supported for unprivileged --private-only installs (do not run with root/sudo)" >&2
        exit 2
    fi
fi

need_sudo=1
if [ "$my_uid" -eq 0 ]; then
    need_sudo=0
elif [ "$private_only" -eq 1 ]; then
    case "$prefix" in
        /usr|/usr/*|/lib|/lib/*|/lib64|/lib64/*|/bin|/bin/*|/sbin|/sbin/*|/opt|/opt/*|/etc|/etc/*)
            need_sudo=1
            ;;
        *)
            probe="$prefix"
            while [ ! -e "$probe" ]; do
                parent="$(dirname "$probe")"
                [ "$parent" != "$probe" ] || break
                probe="$parent"
            done
            if [ -d "$probe" ] && [ -w "$probe" ]; then
                need_sudo=0
            fi
            ;;
    esac
fi

privileged=0
if [ "$need_sudo" -eq 1 ] || [ "$my_uid" -eq 0 ]; then
    privileged=1
fi

if [ "$prefix_explicit" -eq 1 ] && [ "$prefix" != "/usr/local" ] && [ "$privileged" -ne 0 ]; then
    echo "install.sh: custom --prefix is only supported for unprivileged --private-only installs: $prefix" >&2
    exit 2
fi

if [ -n "${KMSCUA_PREBUILT_CUA:-}" ]; then
    if [ "$private_only" -ne 1 ] || [ "$privileged" -ne 0 ]; then
        echo "install.sh: KMSCUA_PREBUILT_CUA is only permitted for unprivileged --private-only installs" >&2
        exit 2
    fi
fi

py_bin="/usr/bin/python3"
if [ ! -x "$py_bin" ]; then
    py_bin="python3"
fi

# Validate existing destination directories and binary leaves before building or running elevated
# commands: destination leaf dirs cannot be group/world-writable even if sticky (1777), and binary
# targets must be absent or regular files (never symlinks or directories).
"$py_bin" -I -B - "$prefix" "$privileged" "$my_uid" "$private_only" <<'PY'
import errno, os, re, stat, sys


def _lstat_or_none(path: str):
    try:
        return os.lstat(path)
    except FileNotFoundError:
        return None
    except OSError as err:
        if err.errno == errno.ENOENT:
            return None
        raise


prefix = re.sub(r"/+", "/", sys.argv[1]).rstrip("/") or "/"
privileged = sys.argv[2] == "1"
my_uid = int(sys.argv[3])
private_only = sys.argv[4] == "1"

if prefix == "/" or not prefix.startswith("/"):
    sys.exit(f"install.sh: invalid normalized --prefix: {prefix}")

dest_dirs = (
    prefix,
    f"{prefix}/bin",
    f"{prefix}/lib",
    f"{prefix}/lib/kmscua",
    f"{prefix}/lib/kmscua/private-desktop",
)
dest_dir_set = {re.sub(r"/+", "/", os.path.normpath(p)) for p in dest_dirs}
want_owners = (0,) if privileged else (0, my_uid)

for check_path in dest_dirs:
    cur = "/"
    parts = [p for p in check_path.split("/") if p]
    for part in parts:
        cur = os.path.join(cur, part)
        st = _lstat_or_none(cur)
        if st is None:
            break
        if stat.S_ISLNK(st.st_mode):
            sys.exit(f"install.sh: refusing symlink component in destination: {cur}")
        if not stat.S_ISDIR(st.st_mode):
            sys.exit(f"install.sh: destination component is not a directory: {cur}")
        if st.st_uid not in want_owners:
            sys.exit(f"install.sh: untrusted owner on destination component: {cur}")
        norm_cur = re.sub(r"/+", "/", os.path.normpath(cur))
        if norm_cur in dest_dir_set:
            if (st.st_mode & 0o022) != 0:
                sys.exit(
                    f"install.sh: writable destination directory refused (including sticky 1777): {cur}"
                )
        elif (st.st_mode & 0o022) and not (st.st_mode & stat.S_ISVTX):
            sys.exit(f"install.sh: writable non-sticky ancestor directory refused: {cur}")

bin_leaves = [f"{prefix}/bin/cua"]
if not private_only:
    bin_leaves.append(f"{prefix}/bin/cuad")
for leaf in bin_leaves:
    lst = _lstat_or_none(leaf)
    if lst is None:
        continue
    if stat.S_ISLNK(lst.st_mode) or not stat.S_ISREG(lst.st_mode):
        sys.exit(f"install.sh: existing binary target is not a regular file: {leaf}")
    if lst.st_uid not in want_owners:
        sys.exit(f"install.sh: untrusted owner on existing binary target: {leaf}")
PY

exec_priv() {
    if [ "$need_sudo" -eq 1 ]; then
        if [ -n "$tablet_tmp" ]; then
            # Keep outer shell EXIT cleanup alive across `sudo` in case the interactive password
            # prompt is aborted before Python starts, while ignoring INT/TERM/HUP in the outer
            # shell so terminal/group signals are handled solely by `sudo`/Python (never returning
            # 143 from the outer shell after a committed exit-0 upgrade).
            trap '' INT TERM HUP
            sudo "$@"
            exit $?
        fi
        trap - EXIT INT TERM HUP
        exec sudo "$@"
    else
        trap - EXIT INT TERM HUP
        exec "$@"
    fi
}

tablet_tmp=""
cleanup_build_tmp() {
    if [ -n "$tablet_tmp" ] && [ -d "$tablet_tmp" ]; then
        rm -rf -- "$tablet_tmp" || true
    fi
}
trap 'cleanup_build_tmp' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

if [ "$with_tablet" -eq 1 ]; then
    tablet_tmp="$(umask 077 && mktemp -d /tmp/kmscua-tablet-build.XXXXXXXXXX)"
    "$here/private-desktop/build-tablet" "$tablet_tmp/tablet.so"
fi

cua_bin="${KMSCUA_PREBUILT_CUA:-}"
cuad_bin=""
if [ "$private_only" -eq 1 ]; then
    if [ -z "$cua_bin" ]; then
        cargo build --release --locked -p cua --manifest-path "$here/Cargo.toml"
        cua_bin="$here/target/release/cua"
    fi
else
    git -C "$here" submodule update --init
    cargo build --release --locked -p cua -p cuad --manifest-path "$here/Cargo.toml"
    cua_bin="$here/target/release/cua"
    cuad_bin="$here/target/release/cuad"
fi

quoted_cua="$(shell_quote "$prefix/bin/cua")"

# Hand over process + signal ownership via `exec_priv` so signals sent to the installer PID are
# handled directly by the transaction (never returning 143 after a committed upgrade), and run
# directory preparation, `.install.lock`, `0700`-parented staging, backup, publication, and
# rollback inside ONE consistent privilege context.
exec_priv "$py_bin" -I -B - \
    "$here" \
    "$prefix" \
    "$private_only" \
    "$with_tablet" \
    "$tablet_tmp" \
    "$cua_bin" \
    "$cuad_bin" \
    "$privileged" \
    "$my_uid" \
    "$user" \
    "$quoted_cua" \
    "${_KMSCUA_TEST_INSTALL_FAIL_AT:-}" \
    "${_KMSCUA_TEST_INSTALL_BARRIER_DIR:-}" <<'PY'
import errno
import os
import re
import shutil
import grp
import pwd
import signal
import stat
import subprocess
import sys
import tempfile
import time

(
    here,
    raw_prefix,
    priv_only_s,
    with_tablet_s,
    tablet_tmp,
    cua_src,
    cuad_src,
    privileged_s,
    caller_uid_s,
    target_user,
    quoted_cua,
    raw_test_hook,
    raw_barrier_dir,
) = sys.argv[1:14]

prefix = re.sub(r"/+", "/", raw_prefix).rstrip("/") or "/"
private_only = priv_only_s == "1"
with_tablet = with_tablet_s == "1"
privileged = privileged_s == "1"
caller_uid = int(caller_uid_s)
eff_uid = os.geteuid()
want_owners = (0,) if privileged else (0, caller_uid, eff_uid)

bindir = f"{prefix}/bin"
kmscua_libdir = f"{prefix}/lib/kmscua"
libdir = f"{kmscua_libdir}/private-desktop"
dest_dirs = (prefix, bindir, f"{prefix}/lib", kmscua_libdir, libdir)
dest_dir_set = {re.sub(r"/+", "/", os.path.normpath(p)) for p in dest_dirs}


class _InstallAbort(Exception):
    def __init__(self, msg: str, exit_code: int = 1) -> None:
        super().__init__(msg)
        self.exit_code = exit_code


def _err_log(msg: str) -> None:
    try:
        os.write(2, (msg + "\n").encode("utf-8", errors="replace"))
    except OSError:
        pass


def _lstat_or_none(path: str):
    """Return `os.stat_result` if `path` exists, `None` ONLY on confirmed `ENOENT`,
    and raise `OSError` on any other error (`EIO`, `EACCES`, `ELOOP`, etc.)."""
    try:
        return os.lstat(path)
    except FileNotFoundError:
        return None
    except OSError as err:
        if err.errno == errno.ENOENT:
            return None
        raise


def _validate_destinations() -> None:
    for check_path in dest_dirs:
        cur = "/"
        for part in [p for p in check_path.split("/") if p]:
            cur = os.path.join(cur, part)
            st = _lstat_or_none(cur)
            if st is None:
                break
            if stat.S_ISLNK(st.st_mode):
                raise _InstallAbort(f"install.sh: refusing symlink component in destination: {cur}", 1)
            if not stat.S_ISDIR(st.st_mode):
                raise _InstallAbort(f"install.sh: destination component is not a directory: {cur}", 1)
            if st.st_uid not in want_owners:
                raise _InstallAbort(f"install.sh: untrusted owner on destination component: {cur}", 1)
            norm_cur = re.sub(r"/+", "/", os.path.normpath(cur))
            if norm_cur in dest_dir_set:
                if (st.st_mode & 0o022) != 0:
                    raise _InstallAbort(
                        f"install.sh: writable destination directory refused (including sticky 1777): {cur}",
                        1,
                    )
            elif (st.st_mode & 0o022) and not (st.st_mode & stat.S_ISVTX):
                raise _InstallAbort(
                    f"install.sh: writable non-sticky ancestor directory refused: {cur}", 1
                )

    bin_leaves = [f"{bindir}/cua"]
    if not private_only:
        bin_leaves.append(f"{bindir}/cuad")
    for leaf in bin_leaves:
        lst = _lstat_or_none(leaf)
        if lst is None:
            continue
        if stat.S_ISLNK(lst.st_mode) or not stat.S_ISREG(lst.st_mode):
            raise _InstallAbort(
                f"install.sh: existing binary target is not a regular file: {leaf}", 1
            )
        if lst.st_uid not in want_owners:
            raise _InstallAbort(
                f"install.sh: untrusted owner on existing binary target: {leaf}", 1
            )


systemd_dir = "/etc/systemd/system"
systemd_unit_dst = "/etc/systemd/system/cuad.service"
systemd_dropin_dir = "/etc/systemd/system/cuad.service.d"
systemd_owner_dst = "/etc/systemd/system/cuad.service.d/owner.conf"
systemd_wants_link = "/etc/systemd/system/multi-user.target.wants/cuad.service"


def _validate_systemd_destinations() -> None:
    if private_only:
        return
    for sys_anc in ("/etc", "/etc/systemd", systemd_dir, systemd_dropin_dir):
        st = _lstat_or_none(sys_anc)
        if st is None:
            continue
        if stat.S_ISLNK(st.st_mode):
            raise _InstallAbort(
                f"install.sh: refusing symlink component in systemd path: {sys_anc}", 1
            )
        if not stat.S_ISDIR(st.st_mode):
            raise _InstallAbort(
                f"install.sh: systemd path component is not a directory: {sys_anc}", 1
            )
        if st.st_uid != 0 or (st.st_mode & 0o022) != 0:
            raise _InstallAbort(
                f"install.sh: untrusted owner or writable mode on systemd directory: {sys_anc}", 1
            )

    for sys_leaf in (systemd_unit_dst, systemd_owner_dst):
        lst = _lstat_or_none(sys_leaf)
        if lst is None:
            continue
        if stat.S_ISLNK(lst.st_mode):
            try:
                link_tgt = os.readlink(sys_leaf)
            except OSError:
                link_tgt = ""
            if link_tgt == "/dev/null":
                raise _InstallAbort(
                    f"install.sh: refusing masked systemd unit/config ({sys_leaf} -> /dev/null); unmask it first",
                    1,
                )
            raise _InstallAbort(
                f"install.sh: refusing symlinked systemd unit/config target: {sys_leaf}", 1
            )
        if not stat.S_ISREG(lst.st_mode):
            raise _InstallAbort(
                f"install.sh: existing systemd target is not a regular file: {sys_leaf}", 1
            )
        if lst.st_uid != 0 or (lst.st_mode & 0o022) != 0:
            raise _InstallAbort(
                f"install.sh: untrusted owner or writable mode on existing systemd target: {sys_leaf}",
                1,
            )


def _stage_exclusive_regular_bytes(dst: str, data: bytes, mode: int) -> None:
    fd = os.open(dst, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, mode)
    try:
        os.fchmod(fd, mode)
        view = memoryview(data)
        off = 0
        while off < len(view):
            off += os.write(fd, view[off:])
    finally:
        os.close(fd)


def _stage_exclusive_copy(src: str, dst: str, mode: int) -> None:
    with open(src, "rb") as sf:
        data = sf.read()
    _stage_exclusive_regular_bytes(dst, data, mode)


def _backup_regular_preserve_metadata(src: str, dst: str, expected_st) -> None:
    """Back up a verified regular non-symlink file into its same-filesystem `0700` work dir via
    no-follow hard link (preserving original inode, UID, GID, mode, ACLs, and xattrs), falling
    back to metadata-preserving copy only on cross-device file bind mounts (`EXDEV`)."""
    try:
        os.link(src, dst, follow_symlinks=False)
    except OSError as err:
        if err.errno != errno.EXDEV:
            raise
        _stage_exclusive_copy(src, dst, expected_st.st_mode & 0o7777)
        os.chown(dst, expected_st.st_uid, expected_st.st_gid, follow_symlinks=False)
        os.chmod(dst, expected_st.st_mode & 0o7777)
        st_b = _lstat_or_none(dst)
        if (
            st_b is None
            or not stat.S_ISREG(st_b.st_mode)
            or st_b.st_uid != expected_st.st_uid
            or st_b.st_gid != expected_st.st_gid
            or (st_b.st_mode & 0o7777) != (expected_st.st_mode & 0o7777)
        ):
            raise _InstallAbort(f"install.sh: failed to verify metadata on backup {dst}", 1)
    else:
        st_b = _lstat_or_none(dst)
        if (
            st_b is None
            or not stat.S_ISREG(st_b.st_mode)
            or (st_b.st_dev, st_b.st_ino) != (expected_st.st_dev, expected_st.st_ino)
        ):
            raise _InstallAbort(f"install.sh: failed to verify hard-linked backup at {dst}", 1)


_VALID_LOGIN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_.-]*\$?$")


def _is_valid_login_token(name: str) -> bool:
    return bool(name) and _VALID_LOGIN_RE.fullmatch(name) is not None


def _resolve_canonical_login(raw_name: str):
    if not _is_valid_login_token(raw_name):
        raise _InstallAbort(f"install.sh: invalid target login name: {raw_name!r}", 1)
    try:
        pw = pwd.getpwnam(raw_name)
    except KeyError:
        raise _InstallAbort(
            f"install.sh: target user login does not exist in passwd database: {raw_name!r}", 1
        )
    if pw.pw_name != raw_name or not _is_valid_login_token(pw.pw_name):
        raise _InstallAbort(
            f"install.sh: non-canonical target login name: {raw_name!r} (resolved {pw.pw_name!r})",
            1,
        )
    return pw


def _inspect_cuad_service_state(*, timeout_s: float = 10.0) -> tuple[str, str, str]:
    try:
        res = subprocess.run(
            [
                "systemctl",
                "show",
                "--property=ActiveState,SubState,InvocationID",
                "cuad.service",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired as terr:
        raise RuntimeError(f"systemctl show cuad.service timed out after {timeout_s:.1f}s") from terr
    out = res.stdout.decode("utf-8", errors="replace")
    err = res.stderr.decode("utf-8", errors="replace").strip()
    if res.returncode != 0:
        raise RuntimeError(
            f"systemctl show cuad.service failed (exit {res.returncode})"
            + (f": {err}" if err else "")
        )
    props: dict[str, str] = {}
    for ln in out.splitlines():
        if "=" in ln:
            k, v = ln.split("=", 1)
            props[k.strip()] = v.strip()
    active_st = props.get("ActiveState", "")
    if not active_st:
        raise RuntimeError("systemctl show cuad.service returned missing ActiveState")
    sub_st = props.get("SubState", "")
    inv_id = props.get("InvocationID", "")
    return active_st, sub_st, inv_id


def _ensure_dir_preserve_existing(target: str) -> None:
    st = _lstat_or_none(target)
    if st is not None:
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise _InstallAbort(f"install.sh: expected directory at {target}", 1)
        return
    parent = os.path.dirname(target)
    if parent and parent != target and _lstat_or_none(parent) is None:
        _ensure_dir_preserve_existing(parent)
    os.mkdir(target, 0o755)
    os.chmod(target, 0o755)


def _install_file(src: str, dst: str, mode: int) -> None:
    shutil.copyfile(src, dst)
    os.chmod(dst, mode)


def _atomic_replace_regular(src: str, dst: str, *, allowed_owners=want_owners) -> None:
    st = _lstat_or_none(dst)
    if st is not None:
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            raise _InstallAbort(f"install.sh: refusing to replace non-regular target: {dst}", 1)
        if st.st_uid not in allowed_owners or (st.st_mode & 0o022) != 0:
            raise _InstallAbort(
                f"install.sh: refusing to replace untrusted or writable target: {dst}", 1
            )
    os.replace(src, dst)


SIGS = {signal.SIGINT, signal.SIGTERM, signal.SIGHUP}
SIG_EXIT = {signal.SIGINT: 130, signal.SIGTERM: 143, signal.SIGHUP: 129}
pending_sig: int | None = None


def _on_signal(signum: int, _frame) -> None:
    global pending_sig
    if pending_sig is None:
        pending_sig = int(signum)


signal.pthread_sigmask(signal.SIG_BLOCK, SIGS)
for _s in SIGS:
    signal.signal(_s, _on_signal)

exit_code = 0
lock_dir: str | None = None
stage_parent: str | None = None
stage_lib: str | None = None
stage_lib_path: str | None = None
stage_lib_ready = False
lib_backup_dir: str | None = None
bin_work_dir: str | None = None
systemd_unit_work_dir: str | None = None
systemd_dropin_work_dir: str | None = None
publish_committed = False
had_old_lib = False
confirmed_absent_lib = False
moved_lib = False
had_old_cua = False
confirmed_absent_cua = False
moved_cua = False
had_old_cuad = False
confirmed_absent_cuad = False
moved_cuad = False
cua_new_staged = False
cuad_new_staged = False
had_old_unit = False
confirmed_absent_unit = False
moved_unit = False
unit_new_staged = False
had_old_owner = False
confirmed_absent_owner = False
moved_owner = False
owner_new_staged = False
created_kmscua_group = False
had_prior_wants_link = False
was_previously_active = False
prior_invocation_id = ""
attempted_service_start = False
canonical_user = target_user
target_pw = None
kmscua_gid: int | None = None

try:
    try:
        _validate_destinations()
        _validate_systemd_destinations()

        fixture_st = _lstat_or_none(os.path.join(prefix, ".kmscua-test-fixture"))
        allow_test_hook = (not privileged and prefix.startswith("/tmp/")) or (
            fixture_st is not None and stat.S_ISREG(fixture_st.st_mode)
        )
        test_hook = raw_test_hook if allow_test_hook else ""
        barrier_dir = raw_barrier_dir if (allow_test_hook and raw_barrier_dir) else ""

        def _checkpoint(stage: str) -> None:
            if barrier_dir:
                hold_p = os.path.join(barrier_dir, f"{stage}.hold")
                reached_p = os.path.join(barrier_dir, f"{stage}.reached")
                if _lstat_or_none(hold_p) is not None:
                    with open(reached_p, "w", encoding="utf-8") as rf:
                        rf.write(f"{os.getpid()}\n")
                    dl = time.monotonic() + 10.0
                    while _lstat_or_none(hold_p) is not None and time.monotonic() < dl:
                        time.sleep(0.01)
            if test_hook == f"sigterm_{stage}":
                os.kill(os.getpid(), signal.SIGTERM)
            # Briefly unmask between atomic mutations so any pending OS signal is delivered cleanly
            # here, never mid-mutation or mid-journal update.
            signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGS)
            signal.pthread_sigmask(signal.SIG_BLOCK, SIGS)
            if pending_sig is not None:
                code = SIG_EXIT.get(pending_sig, 128 + pending_sig)
                raise _InstallAbort(
                    f"install.sh: interrupted by signal {pending_sig} at {stage}", code
                )
            if test_hook == "broken_stderr_after_cua" and stage == "after_cua":
                r_err_fd, w_err_fd = os.pipe()
                os.close(r_err_fd)
                os.dup2(w_err_fd, 2)
                os.close(w_err_fd)
                raise _InstallAbort("install.sh: injected broken_stderr_after_cua", 1)
            if test_hook == stage or (
                test_hook in ("fail_restore_lib", "eio_lib_backup_reconcile")
                and stage == "after_cua"
            ):
                raise _InstallAbort(f"install.sh: injected test failure {test_hook}", 1)

        _ensure_dir_preserve_existing(bindir)
        _ensure_dir_preserve_existing(kmscua_libdir)
        _validate_destinations()

        # Acquire `.install.lock` BEFORE any account (`getent`/`groupadd`/`usermod`) or systemd
        # directory/enablement mutations so a contended install leaves accounts untouched!
        cand_lock = os.path.join(kmscua_libdir, ".install.lock")
        try:
            os.mkdir(cand_lock, 0o700)
        except FileExistsError:
            raise _InstallAbort(
                f"install.sh: another installation is in progress (lock held at {cand_lock})", 1
            )
        lock_dir = cand_lock

        _checkpoint("after_lock")

        if not private_only:
            target_pw = _resolve_canonical_login(target_user)
            canonical_user = target_pw.pw_name
            _validate_systemd_destinations()
            try:
                init_active, init_sub, init_inv = _inspect_cuad_service_state()
            except (RuntimeError, OSError) as serr:
                raise _InstallAbort(
                    f"install.sh: cannot inspect cuad.service state before install: {serr}", 1
                )
            if (
                init_active in ("activating", "deactivating", "reloading")
                or init_sub == "auto-restart"
            ):
                raise _InstallAbort(
                    "install.sh: cuad.service is mid-transition "
                    f"(ActiveState={init_active}, SubState={init_sub}); "
                    "wait for it to settle before installing",
                    1,
                )
            if init_active == "active":
                if not init_inv:
                    raise _InstallAbort(
                        "install.sh: active cuad.service reported empty InvocationID", 1
                    )
                was_previously_active = True
                prior_invocation_id = init_inv
            elif init_active in ("inactive", "failed"):
                was_previously_active = False
                prior_invocation_id = ""
            else:
                raise _InstallAbort(
                    "install.sh: unexpected cuad.service state "
                    f"(ActiveState={init_active!r}, SubState={init_sub!r})",
                    1,
                )
            _ensure_dir_preserve_existing(systemd_dir)
            _ensure_dir_preserve_existing(systemd_dropin_dir)
            _validate_systemd_destinations()
            had_prior_wants_link = _lstat_or_none(systemd_wants_link) is not None
            try:
                kmscua_gid = grp.getgrnam("kmscua").gr_gid
            except KeyError:
                subprocess.run(["groupadd", "--system", "kmscua"], check=True)
                created_kmscua_group = True
                kmscua_gid = grp.getgrnam("kmscua").gr_gid

        # Build the 0755 helper tree inside a mode-0700 staging parent so partial contents are
        # never world-traversable prior to atomic publication.
        stage_parent = tempfile.mkdtemp(prefix=".private-desktop.stage.", dir=kmscua_libdir)
        os.chmod(stage_parent, 0o700)
        stage_lib = os.path.join(stage_parent, "private-desktop")
        os.mkdir(stage_lib, 0o755)
        os.chmod(stage_lib, 0o755)
        stage_lib_path = stage_lib

        lib_backup_dir = tempfile.mkdtemp(prefix=".private-desktop.bak.", dir=kmscua_libdir)
        os.chmod(lib_backup_dir, 0o700)
        bin_work_dir = tempfile.mkdtemp(prefix=".kmscua-bin-stage.", dir=bindir)
        os.chmod(bin_work_dir, 0o700)

        for script in ("start", "control", "view"):
            _install_file(
                os.path.join(here, "private-desktop", script),
                os.path.join(stage_lib, script),
                0o755,
            )
        for module in ("session.py", "pointer.py", "tablet.py"):
            _install_file(
                os.path.join(here, "private-desktop", module),
                os.path.join(stage_lib, module),
                0o644,
            )
        if with_tablet:
            deps_dir = os.path.join(stage_lib, ".deps")
            os.mkdir(deps_dir, 0o755)
            os.chmod(deps_dir, 0o755)
            _install_file(
                os.path.join(tablet_tmp, "tablet.so"),
                os.path.join(deps_dir, "tablet.so"),
                0o644,
            )

        cua_new = os.path.join(bin_work_dir, "cua.new")
        cua_bak = os.path.join(bin_work_dir, "cua.bak")
        cua_dst = os.path.join(bindir, "cua")
        _install_file(cua_src, cua_new, 0o755)
        cua_new_staged = True

        cuad_new = os.path.join(bin_work_dir, "cuad.new")
        cuad_bak = os.path.join(bin_work_dir, "cuad.bak")
        cuad_dst = os.path.join(bindir, "cuad")
        unit_new = ""
        unit_bak = ""
        owner_new = ""
        owner_bak = ""
        if not private_only:
            _install_file(cuad_src, cuad_new, 0o755)
            cuad_new_staged = True
            systemd_unit_work_dir = tempfile.mkdtemp(
                prefix=".kmscua-unit-stage.", dir=systemd_dir
            )
            os.chmod(systemd_unit_work_dir, 0o700)
            systemd_dropin_work_dir = tempfile.mkdtemp(
                prefix=".kmscua-dropin-stage.", dir=systemd_dropin_dir
            )
            os.chmod(systemd_dropin_work_dir, 0o700)
            unit_new = os.path.join(systemd_unit_work_dir, "cuad.service.new")
            unit_bak = os.path.join(systemd_unit_work_dir, "cuad.service.bak")
            owner_new = os.path.join(systemd_dropin_work_dir, "owner.conf.new")
            owner_bak = os.path.join(systemd_dropin_work_dir, "owner.conf.bak")
            _stage_exclusive_copy(
                os.path.join(here, "packaging", "cuad.service"), unit_new, 0o644
            )
            unit_new_staged = True
            _stage_exclusive_regular_bytes(
                owner_new,
                f"[Service]\nEnvironment=KMSCUA_OWNER={canonical_user}\n".encode("utf-8"),
                0o644,
            )
            owner_new_staged = True

        if test_hook == "eio_cua_backup_lookup":
            raise OSError(errno.EIO, "injected EIO on cua backup lookup")
        st_c = _lstat_or_none(cua_dst)
        if st_c is None:
            confirmed_absent_cua = True
        else:
            if stat.S_ISLNK(st_c.st_mode) or not stat.S_ISREG(st_c.st_mode):
                raise _InstallAbort(
                    f"install.sh: existing binary target is not a regular file: {cua_dst}", 1
                )
            _backup_regular_preserve_metadata(cua_dst, cua_bak, st_c)
            had_old_cua = True

        if not private_only:
            st_d = _lstat_or_none(cuad_dst)
            if st_d is None:
                confirmed_absent_cuad = True
            else:
                if stat.S_ISLNK(st_d.st_mode) or not stat.S_ISREG(st_d.st_mode):
                    raise _InstallAbort(
                        f"install.sh: existing binary target is not a regular file: {cuad_dst}", 1
                    )
                _backup_regular_preserve_metadata(cuad_dst, cuad_bak, st_d)
                had_old_cuad = True

            _validate_systemd_destinations()
            st_u = _lstat_or_none(systemd_unit_dst)
            if st_u is None:
                confirmed_absent_unit = True
            else:
                _backup_regular_preserve_metadata(systemd_unit_dst, unit_bak, st_u)
                had_old_unit = True

            st_o = _lstat_or_none(systemd_owner_dst)
            if st_o is None:
                confirmed_absent_owner = True
            else:
                _backup_regular_preserve_metadata(systemd_owner_dst, owner_bak, st_o)
                had_old_owner = True

        _checkpoint("before_old_lib_backup")

        lib_bak_path = os.path.join(lib_backup_dir, "private-desktop")
        st_l = _lstat_or_none(libdir)
        if st_l is None:
            confirmed_absent_lib = True
        else:
            if stat.S_ISLNK(st_l.st_mode) or not stat.S_ISDIR(st_l.st_mode):
                raise _InstallAbort(
                    f"install.sh: existing helper target is not a directory: {libdir}", 1
                )
            os.rename(libdir, lib_bak_path)
            had_old_lib = True

        _checkpoint("after_old_lib_backup")

        if not (had_old_lib or confirmed_absent_lib):
            raise _InstallAbort("install.sh: helper backup state unconfirmed before publish", 1)
        stage_lib_ready = True
        os.rename(stage_lib, libdir)
        stage_lib = None
        moved_lib = True

        _checkpoint("after_lib")
        _checkpoint("before_cua")

        if not (had_old_cua or confirmed_absent_cua):
            raise _InstallAbort("install.sh: cua backup state unconfirmed before publish", 1)
        _atomic_replace_regular(cua_new, cua_dst)
        moved_cua = True

        _checkpoint("after_cua")

        if not private_only:
            _checkpoint("before_cuad")
            if not (had_old_cuad or confirmed_absent_cuad):
                raise _InstallAbort("install.sh: cuad backup state unconfirmed before publish", 1)
            _atomic_replace_regular(cuad_new, cuad_dst)
            moved_cuad = True
            _checkpoint("after_cuad")

            _validate_systemd_destinations()
            if not (had_old_unit or confirmed_absent_unit):
                raise _InstallAbort("install.sh: cuad.service backup state unconfirmed", 1)
            _atomic_replace_regular(unit_new, systemd_unit_dst, allowed_owners=(0,))
            moved_unit = True

            if not (had_old_owner or confirmed_absent_owner):
                raise _InstallAbort("install.sh: owner.conf backup state unconfirmed", 1)
            _atomic_replace_regular(owner_new, systemd_owner_dst, allowed_owners=(0,))
            moved_owner = True
            _checkpoint("after_systemd_files")

            subprocess.run(["systemctl", "daemon-reload"], check=True)
            attempted_service_start = True
            subprocess.run(["systemctl", "enable", "--now", "cuad.service"], check=True)
            _checkpoint("before_usermod")
            assert target_pw is not None and kmscua_gid is not None
            user_gids = set(os.getgrouplist(canonical_user, target_pw.pw_gid))
            user_gids.add(target_pw.pw_gid)
            if kmscua_gid not in user_gids:
                subprocess.run(["usermod", "-aG", "kmscua", canonical_user], check=True)

        publish_committed = True
    except BaseException as exc:
        exit_code = exc.exit_code if isinstance(exc, _InstallAbort) else 1
        msg = str(exc) if str(exc) else repr(exc)
        _err_log(msg)

        # Preserve backups by default unless restoration (or confirmed non-existence) succeeds!
        can_delete_lib_backup = False
        can_delete_bin_backup = False
        can_delete_unit_backup = False
        can_delete_owner_backup = False
        if not publish_committed and lock_dir is not None:
            cua_dst = os.path.join(bindir, "cua")
            cuad_dst = os.path.join(bindir, "cuad")
            cua_bak = os.path.join(bin_work_dir, "cua.bak") if bin_work_dir else ""
            cuad_bak = os.path.join(bin_work_dir, "cuad.bak") if bin_work_dir else ""
            cua_new = os.path.join(bin_work_dir, "cua.new") if bin_work_dir else ""
            cuad_new = os.path.join(bin_work_dir, "cuad.new") if bin_work_dir else ""
            unit_bak = (
                os.path.join(systemd_unit_work_dir, "cuad.service.bak")
                if systemd_unit_work_dir
                else ""
            )
            unit_new = (
                os.path.join(systemd_unit_work_dir, "cuad.service.new")
                if systemd_unit_work_dir
                else ""
            )
            owner_bak = (
                os.path.join(systemd_dropin_work_dir, "owner.conf.bak")
                if systemd_dropin_work_dir
                else ""
            )
            owner_new = (
                os.path.join(systemd_dropin_work_dir, "owner.conf.new")
                if systemd_dropin_work_dir
                else ""
            )
            lib_bak_path = (
                os.path.join(lib_backup_dir, "private-desktop") if lib_backup_dir else ""
            )

            allow_destructive_rollback = True
            if private_only:
                can_delete_unit_backup = True
                can_delete_owner_backup = True
            else:
                need_daemon_reload = False
                # Stop and verify shutdown of any newly activated (or replaced) `cuad.service`
                # invocation FIRST (before undoing unit files, binaries, helpers, or group!),
                # while preserving an already-active daemon whose `InvocationID` is unchanged.
                if attempted_service_start:
                    must_stop_new = not was_previously_active
                    stop_diag = ""
                    uncertain_prior_invocation = False
                    stop_deadline = time.monotonic() + 30.0
                    if was_previously_active:
                        must_stop_new = False
                        settled_prior = False
                        for probe_attempt in range(3):
                            if probe_attempt > 0:
                                time.sleep(0.05)
                            rem_t = max(0.5, min(5.0, stop_deadline - time.monotonic()))
                            try:
                                cur_act, cur_sub, cur_inv = _inspect_cuad_service_state(
                                    timeout_s=rem_t
                                )
                            except (RuntimeError, OSError) as perr:
                                stop_diag = f"cannot verify post-activation state: {perr}"
                                continue
                            if cur_act in ("inactive", "failed") and cur_sub != "auto-restart":
                                settled_prior = True
                                break
                            if (
                                bool(cur_inv)
                                and cur_inv == prior_invocation_id
                                and cur_sub != "auto-restart"
                                and cur_act in ("active", "reloading")
                            ):
                                settled_prior = True
                                break
                            if bool(cur_inv) and cur_inv != prior_invocation_id:
                                must_stop_new = True
                                settled_prior = True
                                stop_diag = (
                                    f"replacement InvocationID={cur_inv} "
                                    f"(prior {prior_invocation_id})"
                                )
                                break
                            stop_diag = (
                                f"uncertain prior service state ActiveState={cur_act},"
                                f"SubState={cur_sub},InvocationID={cur_inv!r}"
                            )
                        if not settled_prior:
                            allow_destructive_rollback = False
                            uncertain_prior_invocation = True

                    if must_stop_new:
                        need_daemon_reload = True
                        confirmed_stopped = False
                        last_stop_cmd_err = ""
                        for stop_attempt in range(3):
                            if time.monotonic() >= stop_deadline and stop_attempt > 0:
                                break
                            if stop_attempt > 0:
                                time.sleep(0.05)
                            rem_stop = max(0.5, min(10.0, stop_deadline - time.monotonic()))
                            try:
                                stop_res = subprocess.run(
                                    ["systemctl", "stop", "cuad.service"],
                                    stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE,
                                    check=False,
                                    timeout=rem_stop,
                                )
                                stop_err = stop_res.stderr.decode(
                                    "utf-8", errors="replace"
                                ).strip()
                                if stop_res.returncode != 0:
                                    last_stop_cmd_err = (
                                        f"systemctl stop exited {stop_res.returncode}"
                                        + (f": {stop_err}" if stop_err else "")
                                    )
                            except subprocess.TimeoutExpired:
                                last_stop_cmd_err = (
                                    f"systemctl stop timed out after {rem_stop:.1f}s"
                                )
                            except OSError as serr:
                                last_stop_cmd_err = f"systemctl stop failed: {serr}"
                            try:
                                subprocess.run(
                                    ["systemctl", "reset-failed", "cuad.service"],
                                    stdout=subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL,
                                    check=False,
                                    timeout=5.0,
                                )
                            except (subprocess.TimeoutExpired, OSError):
                                pass
                            try:
                                rem_show = max(0.5, min(5.0, stop_deadline - time.monotonic()))
                                st_act, st_sub, _ = _inspect_cuad_service_state(timeout_s=rem_show)
                                if st_act in ("inactive", "failed") and st_sub != "auto-restart":
                                    confirmed_stopped = True
                                    break
                                state_desc = f"ActiveState={st_act},SubState={st_sub}"
                                stop_diag = (
                                    f"{last_stop_cmd_err}; {state_desc}"
                                    if last_stop_cmd_err
                                    else state_desc
                                )
                            except (RuntimeError, OSError) as serr:
                                stop_diag = (
                                    f"{last_stop_cmd_err}; {serr}"
                                    if last_stop_cmd_err
                                    else str(serr)
                                )
                        if not confirmed_stopped:
                            allow_destructive_rollback = False

                    if not allow_destructive_rollback:
                        reason_label = (
                            "could not confirm original cuad.service invocation identity"
                            if uncertain_prior_invocation
                            else "could not confirm shutdown of newly activated cuad.service"
                        )
                        _err_log(
                            f"install.sh: CRITICAL: {reason_label} "
                            f"({stop_diag or 'unknown state'}); reinstating prior owner policy "
                            "while retaining live unit, binaries, kmscua group, and recovery backups "
                            f"at {bin_work_dir}, {lib_backup_dir}, {systemd_unit_work_dir}, "
                            f"{systemd_dropin_work_dir} "
                            "(live listener may still grant access until stopped; "
                            "manual recovery: sudo systemctl stop cuad.service)"
                        )

                # Always reinstate prior `owner.conf` policy (even during non-destructive recovery,
                # preserving `owner.conf.bak` + `owner.conf.rejected` in `systemd_dropin_work_dir`
                # when `not allow_destructive_rollback`) so future starts/reboots never inherit a
                # rejected install's `KMSCUA_OWNER`.
                try:
                    st_owner_new = _lstat_or_none(owner_new) if owner_new else None
                    st_owner_bak = _lstat_or_none(owner_bak) if owner_bak else None
                    eff_moved_owner = moved_owner or (owner_new_staged and st_owner_new is None)
                    eff_had_owner = had_old_owner or (st_owner_bak is not None)
                    if not eff_moved_owner:
                        if allow_destructive_rollback:
                            can_delete_owner_backup = True
                    elif eff_had_owner:
                        if st_owner_bak is None or not stat.S_ISREG(st_owner_bak.st_mode):
                            raise OSError(errno.ENOENT, "missing owner.conf backup")
                        if allow_destructive_rollback:
                            _atomic_replace_regular(
                                owner_bak, systemd_owner_dst, allowed_owners=(0,)
                            )
                            can_delete_owner_backup = True
                        else:
                            assert systemd_dropin_work_dir is not None
                            rej_p = os.path.join(systemd_dropin_work_dir, "owner.conf.rejected")
                            st_cur_o = _lstat_or_none(systemd_owner_dst)
                            if (
                                st_cur_o is not None
                                and stat.S_ISREG(st_cur_o.st_mode)
                                and _lstat_or_none(rej_p) is None
                            ):
                                _backup_regular_preserve_metadata(
                                    systemd_owner_dst, rej_p, st_cur_o
                                )
                            rest_tmp = os.path.join(systemd_dropin_work_dir, "owner.conf.restore")
                            if _lstat_or_none(rest_tmp) is not None:
                                os.unlink(rest_tmp)
                            _backup_regular_preserve_metadata(owner_bak, rest_tmp, st_owner_bak)
                            _atomic_replace_regular(
                                rest_tmp, systemd_owner_dst, allowed_owners=(0,)
                            )
                        need_daemon_reload = True
                    elif confirmed_absent_owner:
                        st_cur_o = _lstat_or_none(systemd_owner_dst)
                        if st_cur_o is not None:
                            if stat.S_ISLNK(st_cur_o.st_mode) or not stat.S_ISREG(
                                st_cur_o.st_mode
                            ):
                                raise RuntimeError("refusing to unlink non-regular owner.conf")
                            if (
                                not allow_destructive_rollback
                                and systemd_dropin_work_dir is not None
                            ):
                                rej_p = os.path.join(
                                    systemd_dropin_work_dir, "owner.conf.rejected"
                                )
                                if _lstat_or_none(rej_p) is None:
                                    _backup_regular_preserve_metadata(
                                        systemd_owner_dst, rej_p, st_cur_o
                                    )
                            os.unlink(systemd_owner_dst)
                            need_daemon_reload = True
                        if allow_destructive_rollback:
                            can_delete_owner_backup = True
                    else:
                        raise RuntimeError("unconfirmed prior owner.conf state")
                except BaseException as rerr:
                    _err_log(
                        f"install.sh: failed to restore {systemd_owner_dst} ({rerr}); retaining backup at {systemd_dropin_work_dir}"
                    )

                if allow_destructive_rollback:
                    try:
                        st_unit_new = _lstat_or_none(unit_new) if unit_new else None
                        st_unit_bak = _lstat_or_none(unit_bak) if unit_bak else None
                        eff_moved_unit = moved_unit or (unit_new_staged and st_unit_new is None)
                        eff_had_unit = had_old_unit or (st_unit_bak is not None)
                        if not eff_moved_unit:
                            can_delete_unit_backup = True
                        elif eff_had_unit:
                            if st_unit_bak is None or not stat.S_ISREG(st_unit_bak.st_mode):
                                raise OSError(errno.ENOENT, "missing cuad.service backup")
                            _atomic_replace_regular(unit_bak, systemd_unit_dst, allowed_owners=(0,))
                            can_delete_unit_backup = True
                            need_daemon_reload = True
                        elif confirmed_absent_unit:
                            st_cur_u = _lstat_or_none(systemd_unit_dst)
                            if st_cur_u is not None:
                                if stat.S_ISLNK(st_cur_u.st_mode) or not stat.S_ISREG(
                                    st_cur_u.st_mode
                                ):
                                    raise RuntimeError(
                                        "refusing to unlink non-regular cuad.service"
                                    )
                                os.unlink(systemd_unit_dst)
                                need_daemon_reload = True
                            can_delete_unit_backup = True
                        else:
                            raise RuntimeError("unconfirmed prior cuad.service state")
                    except BaseException as rerr:
                        _err_log(
                            f"install.sh: failed to restore {systemd_unit_dst} ({rerr}); retaining backup at {systemd_unit_work_dir}"
                        )

                # Reconcile `multi-user.target.wants/cuad.service` purely from its own prior
                # link state (`had_prior_wants_link`), even when a live daemon could not be
                # stopped so a failed install never persists boot enablement across reboot.
                if attempted_service_start and not had_prior_wants_link:
                    need_daemon_reload = True
                    try:
                        st_wl_cur = _lstat_or_none(systemd_wants_link)
                        if st_wl_cur is not None:
                            if not stat.S_ISLNK(st_wl_cur.st_mode):
                                _err_log(
                                    f"install.sh: refusing to remove non-symlink at {systemd_wants_link}"
                                )
                            else:
                                raw_target = os.readlink(systemd_wants_link)
                                resolved_target = os.path.normpath(
                                    raw_target
                                    if os.path.isabs(raw_target)
                                    else os.path.join(
                                        os.path.dirname(systemd_wants_link), raw_target
                                    )
                                )
                                if resolved_target != systemd_unit_dst:
                                    _err_log(
                                        f"install.sh: leaving unexpected symlink at {systemd_wants_link} -> {raw_target}"
                                    )
                                else:
                                    os.unlink(systemd_wants_link)
                    except OSError as derr:
                        _err_log(
                            f"install.sh: failed to remove newly created enablement link {systemd_wants_link}: {derr}"
                        )

                if need_daemon_reload:
                    try:
                        rel_res = subprocess.run(
                            ["systemctl", "daemon-reload"],
                            stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE,
                            check=False,
                            timeout=10.0,
                        )
                        rel_err = rel_res.stderr.decode("utf-8", errors="replace").strip()
                        if rel_res.returncode != 0:
                            _err_log(
                                f"install.sh: recovery systemctl daemon-reload failed (exit {rel_res.returncode}): {rel_err}"
                            )
                    except (subprocess.TimeoutExpired, OSError) as rel_err:
                        _err_log(f"install.sh: recovery systemctl daemon-reload failed: {rel_err}")

            if allow_destructive_rollback:
                cuad_ok = private_only
                if not private_only:
                    try:
                        st_cuad_new = _lstat_or_none(cuad_new) if cuad_new else None
                        st_cuad_bak = _lstat_or_none(cuad_bak) if cuad_bak else None
                        eff_moved_cuad = moved_cuad or (cuad_new_staged and st_cuad_new is None)
                        eff_had_cuad = had_old_cuad or (st_cuad_bak is not None)
                        if not eff_moved_cuad:
                            cuad_ok = True
                        elif eff_had_cuad:
                            if st_cuad_bak is None or not stat.S_ISREG(st_cuad_bak.st_mode):
                                raise OSError(errno.ENOENT, "missing cuad backup")
                            _atomic_replace_regular(cuad_bak, cuad_dst)
                            cuad_ok = True
                        elif confirmed_absent_cuad:
                            if _lstat_or_none(cuad_dst) is not None:
                                os.unlink(cuad_dst)
                            cuad_ok = True
                        else:
                            raise RuntimeError(
                                "unconfirmed prior cuad state; refusing to unlink target"
                            )
                    except BaseException as rerr:
                        _err_log(
                            f"install.sh: failed to restore {cuad_dst} ({rerr}); retaining backup at {bin_work_dir}"
                        )

                cua_ok = False
                try:
                    st_cua_new = _lstat_or_none(cua_new) if cua_new else None
                    st_cua_bak = _lstat_or_none(cua_bak) if cua_bak else None
                    eff_moved_cua = moved_cua or (cua_new_staged and st_cua_new is None)
                    eff_had_cua = had_old_cua or (st_cua_bak is not None)
                    if not eff_moved_cua:
                        cua_ok = True
                    elif eff_had_cua:
                        if st_cua_bak is None or not stat.S_ISREG(st_cua_bak.st_mode):
                            raise OSError(errno.ENOENT, "missing cua backup")
                        _atomic_replace_regular(cua_bak, cua_dst)
                        cua_ok = True
                    elif confirmed_absent_cua:
                        if _lstat_or_none(cua_dst) is not None:
                            os.unlink(cua_dst)
                        cua_ok = True
                    else:
                        raise RuntimeError("unconfirmed prior cua state; refusing to unlink target")
                except BaseException as rerr:
                    _err_log(
                        f"install.sh: failed to restore {cua_dst} ({rerr}); retaining backup at {bin_work_dir}"
                    )

                can_delete_bin_backup = cua_ok and cuad_ok

                try:
                    if test_hook == "eio_lib_backup_reconcile":
                        raise OSError(errno.EIO, "injected EIO on helper backup lookup")
                    st_lib_bak = _lstat_or_none(lib_bak_path) if lib_bak_path else None
                    lib_bak_is_dir = (
                        st_lib_bak is not None
                        and not stat.S_ISLNK(st_lib_bak.st_mode)
                        and stat.S_ISDIR(st_lib_bak.st_mode)
                    )
                    st_stage_cur = _lstat_or_none(stage_lib_path) if stage_lib_path else None
                    st_libdir_cur = _lstat_or_none(libdir)
                    eff_moved_lib = moved_lib or (
                        stage_lib_ready and st_stage_cur is None and st_libdir_cur is not None
                    )
                    eff_had_lib = had_old_lib or (st_lib_bak is not None)
                    if eff_had_lib:
                        if not lib_bak_is_dir:
                            if (
                                not eff_moved_lib
                                and st_libdir_cur is not None
                                and stat.S_ISDIR(st_libdir_cur.st_mode)
                            ):
                                can_delete_lib_backup = True
                            else:
                                raise OSError(errno.ENOENT, "missing private-desktop helper backup")
                        else:
                            if test_hook == "fail_restore_lib":
                                raise OSError(errno.EIO, "injected helper restore failure")
                            if eff_moved_lib and _lstat_or_none(libdir) is not None:
                                shutil.rmtree(libdir)
                            if _lstat_or_none(libdir) is not None:
                                raise OSError(errno.EEXIST, f"destination still exists at {libdir}")
                            os.rename(lib_bak_path, libdir)
                            can_delete_lib_backup = True
                    elif confirmed_absent_lib:
                        if eff_moved_lib and st_libdir_cur is not None:
                            shutil.rmtree(libdir)
                        can_delete_lib_backup = True
                    elif not eff_moved_lib and st_lib_bak is None:
                        can_delete_lib_backup = True
                    else:
                        raise RuntimeError("unconfirmed prior helper state; retaining backup dir")
                except BaseException as rerr:
                    can_delete_lib_backup = False
                    _err_log(
                        f"install.sh: failed to restore {libdir} ({rerr}); retaining backup at {lib_backup_dir}"
                    )

                if not private_only and created_kmscua_group:
                    try:
                        gd_res = subprocess.run(
                            ["groupdel", "kmscua"],
                            stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE,
                            check=False,
                        )
                        gd_err = gd_res.stderr.decode("utf-8", errors="replace").strip()
                        if gd_res.returncode != 0:
                            _err_log(
                                f"install.sh: recovery groupdel kmscua failed (exit {gd_res.returncode}): {gd_err}"
                            )
                    except OSError as gd_err:
                        _err_log(f"install.sh: recovery groupdel kmscua failed: {gd_err}")

        if stage_parent is not None:
            shutil.rmtree(stage_parent, ignore_errors=True)
        if lib_backup_dir is not None and can_delete_lib_backup:
            shutil.rmtree(lib_backup_dir, ignore_errors=True)
        if bin_work_dir is not None and can_delete_bin_backup:
            shutil.rmtree(bin_work_dir, ignore_errors=True)
        if systemd_unit_work_dir is not None and can_delete_unit_backup:
            shutil.rmtree(systemd_unit_work_dir, ignore_errors=True)
        if systemd_dropin_work_dir is not None and can_delete_owner_backup:
            shutil.rmtree(systemd_dropin_work_dir, ignore_errors=True)
    else:
        if stage_parent is not None:
            shutil.rmtree(stage_parent, ignore_errors=True)
        if lib_backup_dir is not None:
            shutil.rmtree(lib_backup_dir, ignore_errors=True)
        if bin_work_dir is not None:
            shutil.rmtree(bin_work_dir, ignore_errors=True)
        if systemd_unit_work_dir is not None:
            shutil.rmtree(systemd_unit_work_dir, ignore_errors=True)
        if systemd_dropin_work_dir is not None:
            shutil.rmtree(systemd_dropin_work_dir, ignore_errors=True)
finally:
    if tablet_tmp:
        shutil.rmtree(tablet_tmp, ignore_errors=True)
    if lock_dir is not None:
        try:
            os.rmdir(lock_dir)
        except OSError:
            pass

if exit_code != 0:
    sys.exit(exit_code)

signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGS)
for _s in SIGS:
    signal.signal(_s, signal.SIG_DFL)

if private_only:
    print(f"Installed cua and private-desktop helpers under {prefix}.")
    print(f"codex mcp add kmscua-private -- {quoted_cua} --private-lazy mcp")
    sys.exit(0)

if not raw_test_hook:
    time.sleep(2.0)
subprocess.run(["systemctl", "--no-pager", "--lines=5", "status", "cuad.service"], check=False)

print(f"Installed for {canonical_user}. Restart an existing daemon with sudo systemctl restart cuad.")
print(f"codex mcp add kmscua -- {quoted_cua} mcp")
print(f"codex mcp add kmscua-private -- {quoted_cua} --private-lazy mcp")
PY
