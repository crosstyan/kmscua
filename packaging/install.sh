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
# Normalize trailing slashes (except root `/`, which is rejected below).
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

# Validate existing destination directories and binary leaves before building or running elevated
# commands: destination leaf dirs cannot be group/world-writable even if sticky (1777), and binary
# targets must be absent or regular files (never symlinks or directories).
python3 - "$prefix" "$privileged" "$my_uid" "$private_only" <<'PY'
import os, stat, sys
prefix = sys.argv[1]
privileged = sys.argv[2] == "1"
my_uid = int(sys.argv[3])
private_only = sys.argv[4] == "1"

dest_dirs = (
    prefix,
    f"{prefix}/bin",
    f"{prefix}/lib",
    f"{prefix}/lib/kmscua",
    f"{prefix}/lib/kmscua/private-desktop",
)
dest_dir_set = {os.path.normpath(p) for p in dest_dirs}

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
        want_owners = (0,) if privileged else (0, my_uid)
        if st.st_uid not in want_owners:
            sys.exit(f"install.sh: untrusted owner on destination component: {cur}")
        if os.path.normpath(cur) in dest_dir_set:
            if (st.st_mode & 0o022) != 0:
                sys.exit(f"install.sh: writable destination directory refused (including sticky 1777): {cur}")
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
    want_owners = (0,) if privileged else (0, my_uid)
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

ensure_dir_preserve_existing() {
    if [ ! -d "$1" ]; then
        if [ "$(dirname "$1")" != "$1" ] && [ ! -d "$(dirname "$1")" ]; then
            ensure_dir_preserve_existing "$(dirname "$1")"
        fi
        run_priv mkdir -m 0755 "$1"
    fi
}

atomic_replace_file() {
    run_priv python3 - "$1" "$2" <<'PY'
import os, stat, sys
src, dst = sys.argv[1], sys.argv[2]
if os.path.lexists(dst):
    st = os.lstat(dst)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        sys.exit(f"install.sh: refusing to replace non-regular target: {dst}")
os.replace(src, dst)
PY
}

tablet_tmp=""
lock_dir=""
stage_lib=""
lib_backup_dir=""
bin_work_dir=""
publish_committed=0
moved_lib=0
had_old_lib=0
moved_cua=0
had_old_cua=0
moved_cuad=0
had_old_cuad=0

cleanup() {
    if [ "$publish_committed" -eq 0 ]; then
        if [ "$moved_cuad" -eq 1 ]; then
            if [ "$had_old_cuad" -eq 1 ] && [ -n "$bin_work_dir" ] && [ -f "$bin_work_dir/cuad.bak" ]; then
                atomic_replace_file "$bin_work_dir/cuad.bak" "$bindir/cuad" || true
            else
                run_priv rm -f -- "$bindir/cuad" || true
            fi
        fi
        if [ "$moved_cua" -eq 1 ]; then
            if [ "$had_old_cua" -eq 1 ] && [ -n "$bin_work_dir" ] && [ -f "$bin_work_dir/cua.bak" ]; then
                atomic_replace_file "$bin_work_dir/cua.bak" "$bindir/cua" || true
            else
                run_priv rm -f -- "$bindir/cua" || true
            fi
        fi
        if [ "$moved_lib" -eq 1 ]; then
            run_priv rm -rf -- "$libdir" || true
        fi
        if [ "$had_old_lib" -eq 1 ] && [ -n "$lib_backup_dir" ] && [ -d "$lib_backup_dir/private-desktop" ] && [ ! -e "$libdir" ]; then
            run_priv mv -- "$lib_backup_dir/private-desktop" "$libdir" || true
        fi
    fi
    if [ -n "$stage_lib" ] && [ -d "$stage_lib" ]; then
        run_priv rm -rf -- "$stage_lib" || true
    fi
    if [ -n "$lib_backup_dir" ] && [ -d "$lib_backup_dir" ]; then
        run_priv rm -rf -- "$lib_backup_dir" || true
    fi
    if [ -n "$bin_work_dir" ] && [ -d "$bin_work_dir" ]; then
        run_priv rm -rf -- "$bin_work_dir" || true
    fi
    if [ -n "$lock_dir" ] && [ -d "$lock_dir" ]; then
        run_priv rmdir -- "$lock_dir" || true
    fi
    if [ -n "$tablet_tmp" ] && [ -d "$tablet_tmp" ]; then
        rm -rf -- "$tablet_tmp" || true
    fi
}
trap 'cleanup' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

if [ "$with_tablet" -eq 1 ]; then
    tablet_tmp="$(umask 077 && mktemp -d /tmp/kmscua-tablet-build.XXXXXXXXXX)"
    "$here/private-desktop/build-tablet" "$tablet_tmp/tablet.so"
fi

cua_bin="${KMSCUA_PREBUILT_CUA:-}"
if [ "$private_only" -eq 1 ]; then
    if [ -z "$cua_bin" ]; then
        cargo build --release --locked -p cua --manifest-path "$here/Cargo.toml"
        cua_bin="$here/target/release/cua"
    fi
else
    git -C "$here" submodule update --init
    cargo build --release --locked -p cua -p cuad --manifest-path "$here/Cargo.toml"
    cua_bin="$here/target/release/cua"
fi

bindir="$prefix/bin"
kmscua_libdir="$prefix/lib/kmscua"
libdir="$kmscua_libdir/private-desktop"

ensure_dir_preserve_existing "$bindir"
ensure_dir_preserve_existing "$kmscua_libdir"

# Serialize concurrent publication in `$kmscua_libdir` without pre-deleting any existing backup.
if ! run_priv mkdir -m 0700 "$kmscua_libdir/.install.lock" 2>/dev/null; then
    echo "install.sh: another installation is in progress (lock held at $kmscua_libdir/.install.lock)" >&2
    exit 1
fi
lock_dir="$kmscua_libdir/.install.lock"

stage_lib="$(run_priv mktemp -d "$kmscua_libdir/.private-desktop.stage.XXXXXXXXXX")"
run_priv chmod 0755 "$stage_lib"
lib_backup_dir="$(run_priv mktemp -d "$kmscua_libdir/.private-desktop.bak.XXXXXXXXXX")"
bin_work_dir="$(run_priv mktemp -d "$bindir/.kmscua-bin-stage.XXXXXXXXXX")"

for script in start control view; do
    run_priv install -m 0755 "$here/private-desktop/$script" "$stage_lib/$script"
done
for module in session.py pointer.py tablet.py; do
    run_priv install -m 0644 "$here/private-desktop/$module" "$stage_lib/$module"
done
if [ "$with_tablet" -eq 1 ]; then
    run_priv mkdir -m 0755 "$stage_lib/.deps"
    run_priv install -m 0644 "$tablet_tmp/tablet.so" "$stage_lib/.deps/tablet.so"
fi
run_priv install -m 0755 "$cua_bin" "$bin_work_dir/cua.new"

if [ "$private_only" -eq 0 ]; then
    run_priv install -m 0755 "$here/target/release/cuad" "$bin_work_dir/cuad.new"
fi

if [ -f "$bindir/cua" ]; then
    run_priv cp -p -- "$bindir/cua" "$bin_work_dir/cua.bak"
    had_old_cua=1
fi
if [ "$private_only" -eq 0 ] && [ -f "$bindir/cuad" ]; then
    run_priv cp -p -- "$bindir/cuad" "$bin_work_dir/cuad.bak"
    had_old_cuad=1
fi

test_fail_stage=""
if [ "$privileged" -eq 0 ] && [ -n "${_KMSCUA_TEST_INSTALL_FAIL_AT:-}" ]; then
    test_fail_stage="$_KMSCUA_TEST_INSTALL_FAIL_AT"
fi

# Publish staged helpers and binaries as a recoverable set; `cleanup` rolls back all completed
# moves on any failure or INT/TERM/HUP signal until `publish_committed=1`.
if [ -e "$libdir" ]; then
    if [ ! -d "$libdir" ] || [ -L "$libdir" ]; then
        echo "install.sh: existing helper target is not a directory: $libdir" >&2
        exit 1
    fi
    run_priv mv -- "$libdir" "$lib_backup_dir/private-desktop"
    had_old_lib=1
fi
run_priv mv -- "$stage_lib" "$libdir"
stage_lib=""
moved_lib=1

if [ "$test_fail_stage" = "after_lib" ]; then
    echo "install.sh: injected test failure after_lib" >&2
    exit 1
fi

atomic_replace_file "$bin_work_dir/cua.new" "$bindir/cua"
moved_cua=1

if [ "$test_fail_stage" = "after_cua" ]; then
    echo "install.sh: injected test failure after_cua" >&2
    exit 1
fi

if [ "$private_only" -eq 0 ]; then
    atomic_replace_file "$bin_work_dir/cuad.new" "$bindir/cuad"
    moved_cuad=1
    if [ "$test_fail_stage" = "after_cuad" ]; then
        echo "install.sh: injected test failure after_cuad" >&2
        exit 1
    fi
fi

publish_committed=1

quoted_cua="$(shell_quote "$bindir/cua")"

if [ "$private_only" -eq 1 ]; then
    printf 'Installed cua and private-desktop helpers under %s.\n' "$prefix"
    printf 'codex mcp add kmscua-private -- %s --private-lazy mcp\n' "$quoted_cua"
    exit 0
fi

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
