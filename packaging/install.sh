#!/bin/sh
set -eu

here="$(cd "$(dirname "$0")/.." && pwd)"
prefix="/usr/local"
private_only=0
with_tablet=0
user=""

usage() {
    cat <<'EOF'
usage: install.sh [--private-only] [--prefix /ABS/PREFIX] [--with-tablet] [USER]

Options:
  --private-only        Build and install only `cua` and private-desktop helpers
                        (skips cuad, libdrmtap submodule, kmscua group and systemd)
  --prefix /ABS/PREFIX  Installation prefix (default: /usr/local)
  --with-tablet         Compile and install private-desktop/.deps/tablet.so
EOF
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
            shift 2
            ;;
        --prefix=*)
            prefix="${1#--prefix=}"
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

if [ -z "$user" ]; then
    user="${SUDO_USER:-$(id -un)}"
fi

need_sudo=1
if [ "$(id -u)" -eq 0 ]; then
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

run_priv() {
    if [ "$need_sudo" -eq 1 ]; then
        sudo "$@"
    else
        "$@"
    fi
}

tablet_tmp=""
cleanup() {
    if [ -n "$tablet_tmp" ] && [ -d "$tablet_tmp" ]; then
        rm -rf -- "$tablet_tmp"
    fi
}
trap cleanup EXIT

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
libdir="$prefix/lib/kmscua/private-desktop"

run_priv install -d -m755 "$bindir" "$prefix/lib" "$prefix/lib/kmscua" "$libdir"
run_priv install -m755 "$cua_bin" "$bindir/cua"
for script in start control view; do
    run_priv install -m755 "$here/private-desktop/$script" "$libdir/$script"
done
for module in session.py pointer.py tablet.py; do
    run_priv install -m644 "$here/private-desktop/$module" "$libdir/$module"
done
if [ "$with_tablet" -eq 1 ]; then
    run_priv install -d -m755 "$libdir/.deps"
    run_priv install -m644 "$tablet_tmp/tablet.so" "$libdir/.deps/tablet.so"
fi

if [ "$private_only" -eq 1 ]; then
    printf 'Installed cua and private-desktop helpers under %s.\n' "$prefix"
    printf 'codex mcp add kmscua-private -- %s/cua --private-lazy mcp\n' "$bindir"
    exit 0
fi

run_priv install -m755 "$here/target/release/cuad" "$bindir/cuad"
getent group kmscua >/dev/null || run_priv groupadd --system kmscua
run_priv usermod -aG kmscua "$user"
run_priv install -m644 "$here/packaging/cuad.service" /etc/systemd/system/cuad.service
run_priv mkdir -p /etc/systemd/system/cuad.service.d
printf "[Service]\nEnvironment=KMSCUA_OWNER=%s\n" "$user" | run_priv tee /etc/systemd/system/cuad.service.d/owner.conf >/dev/null
run_priv systemctl daemon-reload
run_priv systemctl enable --now cuad.service
sleep 2
run_priv systemctl --no-pager --lines=5 status cuad.service || true

printf 'Installed for %s. Restart an existing daemon with sudo systemctl restart cuad.\n' "$user"
printf 'codex mcp add kmscua -- %s/cua mcp\n' "$bindir"
printf 'codex mcp add kmscua-private -- %s/cua --private-lazy mcp\n' "$bindir"
