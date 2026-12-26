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
if [ "$private_only" -eq 0 ] && [ "$prefix_explicit" -eq 1 ] && [ "$prefix" != "/usr/local" ]; then
    echo "install.sh: custom --prefix is only supported with --private-only (cuad.service expects /usr/local/bin/cuad)" >&2
    exit 2
fi

if [ -z "$user" ]; then
    user="${SUDO_USER:-$(id -un)}"
fi

my_uid="$(id -u)"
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

if [ -n "${KMSCUA_PREBUILT_CUA:-}" ]; then
    if [ "$private_only" -ne 1 ] || [ "$privileged" -ne 0 ]; then
        echo "install.sh: KMSCUA_PREBUILT_CUA is only permitted for unprivileged --private-only installs" >&2
        exit 2
    fi
fi

# Validate existing destination components before any elevated operation so symlinks, non-dirs,
# or untrusted writable components are refused without modifying existing directory permissions.
python3 - "$prefix" "$privileged" "$my_uid" <<'PY'
import os, stat, sys
prefix = sys.argv[1]
privileged = sys.argv[2] == "1"
my_uid = int(sys.argv[3])
for check_path in (prefix, f"{prefix}/bin", f"{prefix}/lib", f"{prefix}/lib/kmscua", f"{prefix}/lib/kmscua/private-desktop"):
    cur = "/"
    parts = [p for p in check_path.split("/") if p]
    for idx, part in enumerate(parts):
        cur = os.path.join(cur, part)
        if not os.path.lexists(cur):
            break
        st = os.lstat(cur)
        if stat.S_ISLNK(st.st_mode):
            sys.exit(f"install.sh: refusing symlink component in destination: {cur}")
        if not stat.S_ISDIR(st.st_mode):
            sys.exit(f"install.sh: destination component is not a directory: {cur}")
        if privileged:
            if st.st_uid != 0:
                sys.exit(f"install.sh: privileged destination component not owned by root: {cur}")
            if (st.st_mode & 0o022) and not (st.st_mode & stat.S_ISVTX):
                sys.exit(f"install.sh: writable non-sticky destination component refused: {cur}")
        else:
            if st.st_uid not in (0, my_uid):
                sys.exit(f"install.sh: untrusted owner on destination component: {cur}")
            if (st.st_mode & 0o022) and not (st.st_mode & stat.S_ISVTX):
                sys.exit(f"install.sh: writable non-sticky destination component refused: {cur}")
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

tablet_tmp=""
stage_lib=""
backup_lib=""
stage_cua=""
stage_cuad=""

cleanup() {
    if [ -n "$tablet_tmp" ] && [ -d "$tablet_tmp" ]; then
        rm -rf -- "$tablet_tmp" || true
    fi
    if [ -n "$stage_lib" ]; then
        run_priv rm -rf -- "$stage_lib" || true
    fi
    if [ -n "$stage_cua" ]; then
        run_priv rm -f -- "$stage_cua" || true
    fi
    if [ -n "$stage_cuad" ]; then
        run_priv rm -f -- "$stage_cuad" || true
    fi
    if [ -n "$backup_lib" ] && [ -d "$backup_lib" ] && [ ! -d "$libdir" ]; then
        run_priv mv -- "$backup_lib" "$libdir" || true
    fi
}
trap 'cleanup' EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM
trap 'cleanup; exit 129' HUP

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

stage_lib="$kmscua_libdir/.private-desktop.stage.$$"
backup_lib="$kmscua_libdir/.private-desktop.old.$$"
stage_cua="$bindir/.cua.stage.$$"

run_priv rm -rf -- "$stage_lib" "$backup_lib"
run_priv rm -f -- "$stage_cua"
run_priv mkdir -m 0755 "$stage_lib"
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
run_priv install -m 0755 "$cua_bin" "$stage_cua"

if [ "$private_only" -eq 0 ]; then
    stage_cuad="$bindir/.cuad.stage.$$"
    run_priv rm -f -- "$stage_cuad"
    run_priv install -m 0755 "$here/target/release/cuad" "$stage_cuad"
fi

# Atomically publish staged helpers and binaries with rollback if binary swap fails.
if [ -d "$libdir" ]; then
    run_priv mv -- "$libdir" "$backup_lib"
fi
run_priv mv -- "$stage_lib" "$libdir"
stage_lib=""

if ! run_priv mv -f -- "$stage_cua" "$bindir/cua"; then
    run_priv rm -rf -- "$libdir" || true
    if [ -d "$backup_lib" ]; then
        run_priv mv -- "$backup_lib" "$libdir" || true
        backup_lib=""
    fi
    exit 1
fi
stage_cua=""

if [ -n "$stage_cuad" ]; then
    if ! run_priv mv -f -- "$stage_cuad" "$bindir/cuad"; then
        run_priv rm -rf -- "$libdir" || true
        if [ -d "$backup_lib" ]; then
            run_priv mv -- "$backup_lib" "$libdir" || true
            backup_lib=""
        fi
        exit 1
    fi
    stage_cuad=""
fi

if [ -d "$backup_lib" ]; then
    run_priv rm -rf -- "$backup_lib"
    backup_lib=""
fi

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
