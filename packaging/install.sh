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
        echo "install.sh: --prefix must be an absolute path: $prefix" >&2
        exit 2
        ;;
esac
case "/$prefix/" in
    */../*)
        echo "install.sh: --prefix must not contain '..': $prefix" >&2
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
import os, re, stat, sys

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
        if not os.path.lexists(cur):
            break
        st = os.lstat(cur)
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
    if not os.path.lexists(leaf):
        continue
    lst = os.lstat(leaf)
    if stat.S_ISLNK(lst.st_mode) or not stat.S_ISREG(lst.st_mode):
        sys.exit(f"install.sh: existing binary target is not a regular file: {leaf}")
    if lst.st_uid not in want_owners:
        sys.exit(f"install.sh: untrusted owner on existing binary target: {leaf}")
PY

run_priv() {
    if [ "$need_sudo" -eq 1 ]; then
        sudo "$@"
    else
        "$@"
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

# Execute directory preparation, `.install.lock`, staging, backup, atomic publication, and
# signal-protected rollback inside ONE consistent privilege context (`run_priv`).
run_priv "$py_bin" -I -B - \
    "$here" \
    "$prefix" \
    "$private_only" \
    "$with_tablet" \
    "$tablet_tmp" \
    "$cua_bin" \
    "$cuad_bin" \
    "$privileged" \
    "$my_uid" \
    "${_KMSCUA_TEST_INSTALL_FAIL_AT:-}" <<'PY'
import errno
import os
import re
import shutil
import signal
import stat
import sys
import tempfile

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
    raw_test_hook,
) = sys.argv[1:11]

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


def _validate_destinations() -> None:
    for check_path in dest_dirs:
        cur = "/"
        for part in [p for p in check_path.split("/") if p]:
            cur = os.path.join(cur, part)
            if not os.path.lexists(cur):
                break
            st = os.lstat(cur)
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
        if not os.path.lexists(leaf):
            continue
        lst = os.lstat(leaf)
        if stat.S_ISLNK(lst.st_mode) or not stat.S_ISREG(lst.st_mode):
            raise _InstallAbort(
                f"install.sh: existing binary target is not a regular file: {leaf}", 1
            )
        if lst.st_uid not in want_owners:
            raise _InstallAbort(
                f"install.sh: untrusted owner on existing binary target: {leaf}", 1
            )


def _ensure_dir_preserve_existing(target: str) -> None:
    if os.path.lexists(target):
        st = os.lstat(target)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise _InstallAbort(f"install.sh: expected directory at {target}", 1)
        return
    parent = os.path.dirname(target)
    if parent and parent != target and not os.path.lexists(parent):
        _ensure_dir_preserve_existing(parent)
    os.mkdir(target, 0o755)
    os.chmod(target, 0o755)


def _install_file(src: str, dst: str, mode: int) -> None:
    shutil.copyfile(src, dst)
    os.chmod(dst, mode)


def _atomic_replace_regular(src: str, dst: str) -> None:
    if os.path.lexists(dst):
        st = os.lstat(dst)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            raise _InstallAbort(f"install.sh: refusing to replace non-regular target: {dst}", 1)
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

_validate_destinations()

# Test fault/signal hooks are honored ONLY for unprivileged `/tmp/...` test prefixes OR an
# isolated test fixture explicitly marked with `<prefix>/.kmscua-test-fixture`.
allow_test_hook = (not privileged and prefix.startswith("/tmp/")) or os.path.isfile(
    os.path.join(prefix, ".kmscua-test-fixture")
)
test_hook = raw_test_hook if allow_test_hook else ""


def _checkpoint(stage: str) -> None:
    if test_hook == f"sigterm_{stage}":
        os.kill(os.getpid(), signal.SIGTERM)
    # Briefly unmask between atomic mutations so any pending OS signal is delivered cleanly here,
    # never mid-mutation or mid-journal update.
    signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGS)
    signal.pthread_sigmask(signal.SIG_BLOCK, SIGS)
    if pending_sig is not None:
        code = SIG_EXIT.get(pending_sig, 128 + pending_sig)
        raise _InstallAbort(f"install.sh: interrupted by signal {pending_sig} at {stage}", code)
    if test_hook == stage or (test_hook == "fail_restore_lib" and stage == "after_cua"):
        raise _InstallAbort(f"install.sh: injected test failure {test_hook}", 1)


lock_dir: str | None = None
stage_lib: str | None = None
stage_lib_path: str | None = None
stage_lib_ready = False
lib_backup_dir: str | None = None
bin_work_dir: str | None = None
publish_committed = False
had_old_lib = False
moved_lib = False
had_old_cua = False
moved_cua = False
had_old_cuad = False
moved_cuad = False
cua_new_staged = False
cuad_new_staged = False

try:
    _ensure_dir_preserve_existing(bindir)
    _ensure_dir_preserve_existing(kmscua_libdir)
    _validate_destinations()

    cand_lock = os.path.join(kmscua_libdir, ".install.lock")
    try:
        os.mkdir(cand_lock, 0o700)
    except FileExistsError:
        raise _InstallAbort(
            f"install.sh: another installation is in progress (lock held at {cand_lock})", 1
        )
    lock_dir = cand_lock

    _checkpoint("after_lock")

    stage_lib = tempfile.mkdtemp(prefix=".private-desktop.stage.", dir=kmscua_libdir)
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
    if not private_only:
        _install_file(cuad_src, cuad_new, 0o755)
        cuad_new_staged = True

    if os.path.lexists(cua_dst):
        st_c = os.lstat(cua_dst)
        if stat.S_ISLNK(st_c.st_mode) or not stat.S_ISREG(st_c.st_mode):
            raise _InstallAbort(f"install.sh: existing binary target is not a regular file: {cua_dst}", 1)
        shutil.copy2(cua_dst, cua_bak)
        had_old_cua = True

    if not private_only and os.path.lexists(cuad_dst):
        st_d = os.lstat(cuad_dst)
        if stat.S_ISLNK(st_d.st_mode) or not stat.S_ISREG(st_d.st_mode):
            raise _InstallAbort(f"install.sh: existing binary target is not a regular file: {cuad_dst}", 1)
        shutil.copy2(cuad_dst, cuad_bak)
        had_old_cuad = True

    _checkpoint("before_old_lib_backup")

    lib_bak_path = os.path.join(lib_backup_dir, "private-desktop")
    if os.path.lexists(libdir):
        st_l = os.lstat(libdir)
        if stat.S_ISLNK(st_l.st_mode) or not stat.S_ISDIR(st_l.st_mode):
            raise _InstallAbort(f"install.sh: existing helper target is not a directory: {libdir}", 1)
        os.rename(libdir, lib_bak_path)
        had_old_lib = True

    _checkpoint("after_old_lib_backup")

    stage_lib_ready = True
    os.rename(stage_lib, libdir)
    stage_lib = None
    moved_lib = True

    _checkpoint("after_lib")
    _checkpoint("before_cua")

    _atomic_replace_regular(cua_new, cua_dst)
    moved_cua = True

    _checkpoint("after_cua")

    if not private_only:
        _checkpoint("before_cuad")
        _atomic_replace_regular(cuad_new, cuad_dst)
        moved_cuad = True
        _checkpoint("after_cuad")

    publish_committed = True
except BaseException as exc:
    exit_code = exc.exit_code if isinstance(exc, _InstallAbort) else 1
    msg = str(exc) if str(exc) else repr(exc)
    print(msg, file=sys.stderr)

    keep_lib_backup = False
    keep_bin_backup = False
    if not publish_committed and lock_dir is not None:
        # Reconcile both recorded flags AND actual staged/backup state while holding `.install.lock`
        # under `SIG_BLOCK`, and retain any backup whose restoration cannot be confirmed!
        cua_dst = os.path.join(bindir, "cua")
        cuad_dst = os.path.join(bindir, "cuad")
        cua_bak = os.path.join(bin_work_dir, "cua.bak") if bin_work_dir else ""
        cuad_bak = os.path.join(bin_work_dir, "cuad.bak") if bin_work_dir else ""
        cua_new = os.path.join(bin_work_dir, "cua.new") if bin_work_dir else ""
        cuad_new = os.path.join(bin_work_dir, "cuad.new") if bin_work_dir else ""
        lib_bak_path = os.path.join(lib_backup_dir, "private-desktop") if lib_backup_dir else ""

        eff_moved_cuad = moved_cuad or (cuad_new_staged and bool(cuad_new) and not os.path.lexists(cuad_new))
        eff_had_cuad = had_old_cuad or (bool(cuad_bak) and os.path.isfile(cuad_bak))
        if eff_moved_cuad:
            if eff_had_cuad:
                try:
                    if not (cuad_bak and os.path.isfile(cuad_bak)):
                        raise OSError(errno.ENOENT, "missing cuad backup")
                    _atomic_replace_regular(cuad_bak, cuad_dst)
                except BaseException as rerr:
                    keep_bin_backup = True
                    print(
                        f"install.sh: failed to restore {cuad_dst} ({rerr}); retaining backup at {bin_work_dir}",
                        file=sys.stderr,
                    )
            else:
                try:
                    if os.path.lexists(cuad_dst):
                        os.unlink(cuad_dst)
                except OSError as rerr:
                    print(f"install.sh: failed to remove new {cuad_dst}: {rerr}", file=sys.stderr)

        eff_moved_cua = moved_cua or (cua_new_staged and bool(cua_new) and not os.path.lexists(cua_new))
        eff_had_cua = had_old_cua or (bool(cua_bak) and os.path.isfile(cua_bak))
        if eff_moved_cua:
            if eff_had_cua:
                try:
                    if not (cua_bak and os.path.isfile(cua_bak)):
                        raise OSError(errno.ENOENT, "missing cua backup")
                    _atomic_replace_regular(cua_bak, cua_dst)
                except BaseException as rerr:
                    keep_bin_backup = True
                    print(
                        f"install.sh: failed to restore {cua_dst} ({rerr}); retaining backup at {bin_work_dir}",
                        file=sys.stderr,
                    )
            else:
                try:
                    if os.path.lexists(cua_dst):
                        os.unlink(cua_dst)
                except OSError as rerr:
                    print(f"install.sh: failed to remove new {cua_dst}: {rerr}", file=sys.stderr)

        lib_bak_exists = (
            bool(lib_bak_path)
            and os.path.lexists(lib_bak_path)
            and not os.path.islink(lib_bak_path)
            and os.path.isdir(lib_bak_path)
        )
        eff_moved_lib = moved_lib or (
            stage_lib_ready
            and bool(stage_lib_path)
            and not os.path.lexists(stage_lib_path)
            and os.path.lexists(libdir)
        )
        eff_had_lib = had_old_lib or lib_bak_exists
        if eff_had_lib:
            try:
                if not lib_bak_exists:
                    if not os.path.isdir(libdir):
                        raise OSError(errno.ENOENT, "missing private-desktop helper backup")
                else:
                    if test_hook == "fail_restore_lib":
                        raise OSError(errno.EIO, "injected helper restore failure")
                    if eff_moved_lib and os.path.lexists(libdir):
                        shutil.rmtree(libdir)
                    if os.path.lexists(libdir):
                        raise OSError(errno.EEXIST, f"destination still exists at {libdir}")
                    os.rename(lib_bak_path, libdir)
            except BaseException as rerr:
                keep_lib_backup = True
                print(
                    f"install.sh: failed to restore {libdir} ({rerr}); retaining backup at {lib_backup_dir}",
                    file=sys.stderr,
                )
        elif eff_moved_lib and os.path.lexists(libdir):
            try:
                shutil.rmtree(libdir)
            except OSError as rerr:
                print(f"install.sh: failed to remove staged {libdir}: {rerr}", file=sys.stderr)

    if stage_lib is not None and os.path.lexists(stage_lib):
        shutil.rmtree(stage_lib, ignore_errors=True)
    if lib_backup_dir is not None and not keep_lib_backup and os.path.lexists(lib_backup_dir):
        shutil.rmtree(lib_backup_dir, ignore_errors=True)
    if bin_work_dir is not None and not keep_bin_backup and os.path.lexists(bin_work_dir):
        shutil.rmtree(bin_work_dir, ignore_errors=True)
    if lock_dir is not None and os.path.lexists(lock_dir):
        try:
            os.rmdir(lock_dir)
        except OSError:
            pass
    sys.exit(exit_code)

if stage_lib is not None and os.path.lexists(stage_lib):
    shutil.rmtree(stage_lib, ignore_errors=True)
if lib_backup_dir is not None and os.path.lexists(lib_backup_dir):
    shutil.rmtree(lib_backup_dir, ignore_errors=True)
if bin_work_dir is not None and os.path.lexists(bin_work_dir):
    shutil.rmtree(bin_work_dir, ignore_errors=True)
if lock_dir is not None and os.path.lexists(lock_dir):
    os.rmdir(lock_dir)
PY

bindir="$prefix/bin"
quoted_cua="$(shell_quote "$bindir/cua")"

if [ "$private_only" -eq 1 ]; then
    printf 'Installed cua and private-desktop helpers under %s.\n' "$prefix"
    printf 'codex mcp add kmscua-private -- %s --private-lazy mcp\n' "$quoted_cua"
    exit 0
fi

ensure_dir_preserve_existing() {
    if [ ! -d "$1" ]; then
        if [ "$(dirname "$1")" != "$1" ] && [ ! -d "$(dirname "$1")" ]; then
            ensure_dir_preserve_existing "$(dirname "$1")"
        fi
        run_priv mkdir -m 0755 "$1"
    fi
}

getent group kmscua >/dev/null || run_priv groupadd --system kmscua
run_priv usermod -aG kmscua "$user"
run_priv install -m 0644 "$here/packaging/cuad.service" /etc/systemd/system/cuad.service
ensure_dir_preserve_existing /etc/systemd/system/cuad.service.d
printf "[Service]\nEnvironment=KMSCUA_OWNER=%s\n" "$user" | run_priv tee /etc/systemd/system/cuad.service.d/owner.conf >/dev/null
run_priv systemctl daemon-reload
run_priv systemctl enable --now cuad.service
sleep 2
run_priv systemctl --no-pager --lines=5 status cuad.service || true

printf 'Installed for %s. Restart an existing daemon with sudo systemctl restart cuad.\n' "$user"
printf 'codex mcp add kmscua -- %s mcp\n' "$quoted_cua"
printf 'codex mcp add kmscua-private -- %s --private-lazy mcp\n' "$quoted_cua"
