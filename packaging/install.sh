#!/bin/sh
set -eu

here="$(cd "$(dirname "$0")/.." && pwd)"
prefix="/usr/local"
prefix_explicit=0 private_only=0 with_tablet=0
user="" tablet_tmp="" lib_stage="" bin_stage="" unit_stage="" dropin_stage=""

die()  { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
die2() { printf 'install.sh: %s\n' "$*" >&2; exit 2; }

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

shell_quote() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

cleanup() {
    for _d in "$tablet_tmp" "$lib_stage" "$bin_stage" "$unit_stage" "$dropin_stage"; do
        [ -n "$_d" ] && [ -d "$_d" ] && rm -rf -- "$_d" || true
    done
}
trap 'cleanup' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

check_owner() {
    if [ "$2" -eq 1 ]; then
        [ "$1" -eq 0 ] || die "untrusted owner (uid $1) on $4"
    else
        [ "$1" -eq 0 ] || [ "$1" -eq "$3" ] || die "untrusted owner (uid $1) on $4"
    fi
}

check_dir_chain() {
    _cur="" _rest="${1#/}"
    while [ -n "$_rest" ]; do
        case "$_rest" in
            */*) _part="${_rest%%/*}"; _rest="${_rest#*/}" ;;
            *)   _part="$_rest"; _rest="" ;;
        esac
        [ -n "$_part" ] || continue
        _cur="$_cur/$_part"
        [ -e "$_cur" ] || [ -L "$_cur" ] || break
        [ ! -L "$_cur" ] || die "refusing symlink component in destination: $_cur"
        [ -d "$_cur" ] || die "destination component is not a directory: $_cur"
        _info="$(stat -c '%u %a' "$_cur")"
        _uid="${_info%% *}" _mode="${_info#* }"
        check_owner "$_uid" "$2" "$3" "$_cur"
        if [ -z "$_rest" ]; then
            [ $(( 0$_mode & 022 )) -eq 0 ] || die "writable destination directory refused: $_cur"
        elif [ $(( 0$_mode & 022 )) -ne 0 ] && [ $(( 0$_mode & 01000 )) -eq 0 ]; then
            die "writable non-sticky ancestor directory refused: $_cur"
        fi
    done
}

check_bin_leaf() {
    [ -e "$1" ] || [ -L "$1" ] || return 0
    [ ! -L "$1" ] && [ -f "$1" ] || die "existing binary target is not a regular file: $1"
    _info="$(stat -c '%u %a' "$1")"
    check_owner "${_info%% *}" "$2" "$3" "$1"
    [ $(( 0${_info#* } & 022 )) -eq 0 ] || die "writable existing binary target refused: $1"
}

check_dests() {
    _rinfo="$(stat -c '%u %a' /)"
    [ "${_rinfo%% *}" -eq 0 ] || die "untrusted owner on /"
    [ $(( 0${_rinfo#* } & 022 )) -eq 0 ] || [ $(( 0${_rinfo#* } & 01000 )) -ne 0 ] \
        || die "writable non-sticky root directory /"
    for _d in "$1" "$1/bin" "$1/lib" "$1/lib/kmscua" "$1/lib/kmscua/private-desktop"; do
        check_dir_chain "$_d" "$2" "$3"
    done
    check_bin_leaf "$1/bin/cua" "$2" "$3"
    [ "$4" -eq 1 ] || check_bin_leaf "$1/bin/cuad" "$2" "$3"
}

check_user() {
    case "$1" in ""|*"
"*) die "invalid target login name: $1" ;; esac
    printf '%s\n' "$1" | grep -Eq '^[A-Za-z_][A-Za-z0-9_.-]*\$?$' || die "invalid target login name: $1"
    _pw="$(getent passwd -- "$1" 2>/dev/null || true)"
    [ -n "$_pw" ] || die "target user login does not exist in passwd database: $1"
    [ "${_pw%%:*}" = "$1" ] || die "non-canonical target login name: $1"
}

check_systemd() {
    for _d in /etc /etc/systemd /etc/systemd/system /etc/systemd/system/cuad.service.d; do
        [ -e "$_d" ] || [ -L "$_d" ] || continue
        [ ! -L "$_d" ] || die "refusing symlink component in systemd path: $_d"
        [ -d "$_d" ] || die "systemd path component is not a directory: $_d"
        _info="$(stat -c '%u %a' "$_d")"
        [ "${_info%% *}" -eq 0 ] && [ $(( 0${_info#* } & 022 )) -eq 0 ] \
            || die "untrusted owner or writable mode on systemd directory: $_d"
    done
    for _f in /etc/systemd/system/cuad.service /etc/systemd/system/cuad.service.d/owner.conf; do
        [ -e "$_f" ] || [ -L "$_f" ] || continue
        if [ -L "$_f" ]; then
            [ "$(readlink "$_f" 2>/dev/null || true)" = "/dev/null" ] \
                && die "refusing masked systemd unit/config ($_f -> /dev/null); unmask it first"
            die "refusing symlinked systemd unit/config target: $_f"
        fi
        [ -f "$_f" ] || die "existing systemd target is not a regular file: $_f"
        _info="$(stat -c '%u %a' "$_f")"
        [ "${_info%% *}" -eq 0 ] && [ $(( 0${_info#* } & 022 )) -eq 0 ] \
            || die "untrusted owner or writable mode on systemd target: $_f"
    done
}

exchange_dir() {
    if mv --help 2>&1 | grep -q -- '--exchange'; then
        mv -T --exchange "$1" "$2"
    else
        python3 -I -B -c '
import ctypes, os, sys
libc = ctypes.CDLL(None, use_errno=True)
libc.renameat2.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
libc.renameat2.restype = ctypes.c_int
if libc.renameat2(-100, os.fsencode(sys.argv[1]), -100, os.fsencode(sys.argv[2]), 2) != 0:
    err = ctypes.get_errno()
    raise OSError(err, os.strerror(err))
' "$1" "$2"
    fi
}

publish_install() {
    _pfx="$1" _ponly="$2" _wt="$3" _ttmp="$4" _cua="$5" _cuad="$6" _usr="$7" _priv="$8"
    umask 022
    _eff_uid="$(id -u)"
    [ "$_priv" -eq 0 ] || [ "$_eff_uid" -eq 0 ] || die "privileged publish requires root"
    [ "$_ponly" -eq 1 ] || [ "$_eff_uid" -eq 0 ] || die "full install requires root"
    check_dests "$_pfx" "$_priv" "$_eff_uid" "$_ponly"
    if [ "$_ponly" -eq 0 ]; then check_user "$_usr"; check_systemd; fi

    _bindir="$_pfx/bin" _kmscua_lib="$_pfx/lib/kmscua" _libdir="$_pfx/lib/kmscua/private-desktop"
    mkdir -p "$_bindir" "$_kmscua_lib"
    check_dests "$_pfx" "$_priv" "$_eff_uid" "$_ponly"

    # Serialize publication per prefix via flock on the kmscua lib directory inode.
    exec 9<"$_kmscua_lib"
    flock 9
    check_dests "$_pfx" "$_priv" "$_eff_uid" "$_ponly"

    lib_stage="$(umask 077 && mktemp -d "$_kmscua_lib/.private-desktop.stage.XXXXXXXXXX")"
    _slib="$lib_stage/private-desktop"
    mkdir -m 0755 "$_slib" "$_slib/pdlib"
    for _exe in start control view; do install -m 0755 "$here/private-desktop/$_exe" "$_slib/$_exe"; done
    for _mod in pointer.py tablet.py; do install -m 0644 "$here/private-desktop/$_mod" "$_slib/$_mod"; done
    for _sub in __init__.py bootstrap.py paths.py env.py scope.py procs.py server.py; do
        install -m 0644 "$here/private-desktop/pdlib/$_sub" "$_slib/pdlib/$_sub"
    done
    if [ "$_wt" -eq 1 ]; then
        mkdir -m 0755 "$_slib/.deps"
        install -m 0644 "$_ttmp/tablet.so" "$_slib/.deps/tablet.so"
    fi

    bin_stage="$(umask 077 && mktemp -d "$_bindir/.kmscua-bin.stage.XXXXXXXXXX")"
    install -m 0755 "$_cua" "$bin_stage/cua"
    [ "$_ponly" -eq 1 ] || install -m 0755 "$_cuad" "$bin_stage/cuad"

    if [ -e "$_libdir" ] || [ -L "$_libdir" ]; then
        [ ! -L "$_libdir" ] && [ -d "$_libdir" ] || die "existing helper target is not a directory: $_libdir"
        exchange_dir "$_slib" "$_libdir"
    else
        mv -T "$_slib" "$_libdir"
    fi
    mv -f "$bin_stage/cua" "$_bindir/cua"
    [ "$_ponly" -eq 0 ] || return 0

    mv -f "$bin_stage/cuad" "$_bindir/cuad"
    getent group kmscua >/dev/null 2>&1 || groupadd --system kmscua 9<&-
    mkdir -p /etc/systemd/system/cuad.service.d
    check_systemd

    unit_stage="$(umask 077 && mktemp -d /etc/systemd/system/.kmscua-unit.XXXXXXXXXX)"
    install -m 0644 "$here/packaging/cuad.service" "$unit_stage/cuad.service"
    mv -f "$unit_stage/cuad.service" /etc/systemd/system/cuad.service

    dropin_stage="$(umask 077 && mktemp -d /etc/systemd/system/cuad.service.d/.kmscua-owner.XXXXXXXXXX)"
    printf '[Service]\nEnvironment=KMSCUA_OWNER=%s\n' "$_usr" > "$dropin_stage/owner.conf"
    chmod 0644 "$dropin_stage/owner.conf"
    mv -f "$dropin_stage/owner.conf" /etc/systemd/system/cuad.service.d/owner.conf

    systemctl daemon-reload 9<&-
    systemctl enable --now cuad.service 9<&-
    _kmscua_gid="$(getent group kmscua | cut -d: -f3)"
    case " $(id -G "$_usr") " in
        *" $_kmscua_gid "*) ;;
        *) usermod -aG kmscua "$_usr" 9<&- ;;
    esac
}

if [ "${1:-}" = "--_publish" ]; then
    shift; [ "$#" -eq 8 ] || die "internal publish argument mismatch"
    publish_install "$@"; exit 0
fi

while [ "$#" -gt 0 ]; do
    case "$1" in
        --private-only) private_only=1; shift ;;
        --with-tablet)  with_tablet=1; shift ;;
        --prefix)       [ "$#" -ge 2 ] || die2 "--prefix requires an argument"; prefix="$2"; prefix_explicit=1; shift 2 ;;
        --prefix=*)     prefix="${1#--prefix=}"; prefix_explicit=1; shift ;;
        -h|--help)      usage; exit 0 ;;
        --*)            usage >&2; die2 "unknown option: $1" ;;
        *)              [ -z "$user" ] || die2 "unexpected extra argument: $1"; user="$1"; shift ;;
    esac
done

case "$prefix" in
    *"
"*) die2 "--prefix must not contain newlines" ;;
    /*) ;;
    *)  die2 "--prefix must be an absolute path: $prefix" ;;
esac
case "/$prefix/" in */../*) die2 "--prefix must not contain ..: $prefix" ;; esac
while [ "${prefix#*//}" != "$prefix" ]; do prefix="${prefix%%//*}/${prefix#*//}"; done
while [ "$prefix" != "/" ] && [ "${prefix%/}" != "$prefix" ]; do prefix="${prefix%/}"; done
[ "$prefix" != "/" ] || die2 "--prefix cannot be /"

[ -n "$user" ] || user="${SUDO_USER:-$(id -un)}"
my_uid="$(id -u)"
if [ "$prefix_explicit" -eq 1 ] && [ "$prefix" != "/usr/local" ]; then
    if [ "$private_only" -eq 0 ] || [ "$my_uid" -eq 0 ] || [ -n "${SUDO_USER:-}" ]; then
        die2 "custom --prefix is only supported for unprivileged --private-only installs"
    fi
fi

need_sudo=1
if [ "$my_uid" -eq 0 ]; then
    need_sudo=0
elif [ "$private_only" -eq 1 ]; then
    case "$prefix" in
        /usr|/usr/*|/lib|/lib/*|/lib64|/lib64/*|/bin|/bin/*|/sbin|/sbin/*|/opt|/opt/*|/etc|/etc/*) ;;
        *)
            probe="$prefix"
            while [ ! -e "$probe" ] && [ ! -L "$probe" ]; do
                parent="$(dirname "$probe")"
                [ "$parent" != "$probe" ] || break
                probe="$parent"
            done
            if [ -d "$probe" ] && [ -w "$probe" ]; then need_sudo=0; fi ;;
    esac
fi

privileged=0
if [ "$need_sudo" -eq 1 ] || [ "$my_uid" -eq 0 ]; then privileged=1; fi
if [ "$prefix_explicit" -eq 1 ] && [ "$prefix" != "/usr/local" ] && [ "$privileged" -ne 0 ]; then
    die2 "custom --prefix is only supported for unprivileged --private-only installs: $prefix"
fi
if [ -n "${KMSCUA_PREBUILT_CUA:-}" ] && { [ "$private_only" -ne 1 ] || [ "$privileged" -ne 0 ]; }; then
    die2 "KMSCUA_PREBUILT_CUA is only permitted for unprivileged --private-only installs"
fi

check_dests "$prefix" "$privileged" "$my_uid" "$private_only"
if [ "$private_only" -eq 0 ]; then check_user "$user"; check_systemd; fi

if [ "$with_tablet" -eq 1 ]; then
    tablet_tmp="$(umask 077 && mktemp -d /tmp/kmscua-tablet-build.XXXXXXXXXX)"
    "$here/private-desktop/build-tablet" "$tablet_tmp/tablet.so"
fi

cua_bin="${KMSCUA_PREBUILT_CUA:-}" cuad_bin=""
if [ "$private_only" -eq 1 ]; then
    if [ -n "$cua_bin" ]; then
        [ -f "$cua_bin" ] && [ -x "$cua_bin" ] || die "KMSCUA_PREBUILT_CUA is not an executable file: $cua_bin"
    else
        cargo build --release --locked -p cua --manifest-path "$here/Cargo.toml"
        cua_bin="$here/target/release/cua"
    fi
else
    git -C "$here" submodule update --init
    cargo build --release --locked -p cua -p cuad --manifest-path "$here/Cargo.toml"
    cua_bin="$here/target/release/cua" cuad_bin="$here/target/release/cuad"
fi

if [ "$need_sudo" -eq 1 ]; then
    sudo /bin/sh "$here/packaging/install.sh" --_publish \
        "$prefix" "$private_only" "$with_tablet" "$tablet_tmp" "$cua_bin" "$cuad_bin" "$user" "$privileged"
else
    publish_install \
        "$prefix" "$private_only" "$with_tablet" "$tablet_tmp" "$cua_bin" "$cuad_bin" "$user" "$privileged"
fi

quoted_cua="$(shell_quote "$prefix/bin/cua")"
if [ "$private_only" -eq 1 ]; then
    printf 'Installed cua and private-desktop helpers under %s.\n' "$prefix"
    printf 'codex mcp add kmscua-private -- %s --private-lazy mcp\n' "$quoted_cua"
else
    systemctl --no-pager --lines=5 status cuad.service || true
    printf 'Installed for %s. Restart an existing daemon with sudo systemctl restart cuad.\n' "$user"
    printf 'codex mcp add kmscua -- %s mcp\n' "$quoted_cua"
    printf 'codex mcp add kmscua-private -- %s --private-lazy mcp\n' "$quoted_cua"
fi
