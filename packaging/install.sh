#!/bin/sh
set -eu

here="$(cd "$(dirname "$0")/.." && pwd)"
prefix="/usr/local"
prefix_explicit=0 private_only=0 with_tablet=0
user="" tablet_tmp="" bin_stage="" tab_stage="" unit_stage="" dropin_stage=""

die()  { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
die2() { printf 'install.sh: %s\n' "$*" >&2; exit 2; }
shell_quote() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

cleanup() {
    for _d in "$tablet_tmp" "$bin_stage" "$tab_stage" "$unit_stage" "$dropin_stage"; do
        [ -n "$_d" ] && [ -d "$_d" ] && rm -rf -- "$_d" || true
    done
}
trap 'cleanup' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

check_owner() {
    if [ "$2" -eq 1 ]; then [ "$1" -eq 0 ] || die "untrusted owner (uid $1) on $4"
    else [ "$1" -eq 0 ] || [ "$1" -eq "$3" ] || die "untrusted owner (uid $1) on $4"; fi
}

check_dir_chain() {
    _cur="" _rest="${1#/}"
    while [ -n "$_rest" ]; do
        case "$_rest" in */*) _part="${_rest%%/*}" _rest="${_rest#*/}" ;; *) _part="$_rest" _rest="" ;; esac
        [ -n "$_part" ] || continue
        _cur="$_cur/$_part"
        [ -e "$_cur" ] || [ -L "$_cur" ] || break
        [ ! -L "$_cur" ] || die "refusing symlink component in destination: $_cur"
        [ -d "$_cur" ] || die "destination component is not a directory: $_cur"
        _info="$(stat -c '%u %a' "$_cur")"
        check_owner "${_info%% *}" "$2" "$3" "$_cur"
        if [ -z "$_rest" ]; then [ $(( 0${_info#* } & 022 )) -eq 0 ] || die "writable destination directory refused: $_cur"
        elif [ $(( 0${_info#* } & 022 )) -ne 0 ] && [ $(( 0${_info#* } & 01000 )) -eq 0 ]; then
            die "writable non-sticky ancestor directory refused: $_cur"
        fi
    done
}

check_leaf() {
    [ -e "$1" ] || [ -L "$1" ] || return 0
    if [ -L "$1" ]; then
        [ "$(readlink "$1" 2>/dev/null || true)" = "/dev/null" ] && die "refusing masked target ($1 -> /dev/null)"
        die "refusing symlink target: $1"
    fi
    [ -f "$1" ] || die "existing target is not a regular file: $1"
    _info="$(stat -c '%u %a' "$1")"
    check_owner "${_info%% *}" "$2" "$3" "$1"
    [ $(( 0${_info#* } & 022 )) -eq 0 ] || die "writable existing target refused: $1"
}

check_dests() {
    _ri="$(stat -c '%u %a' /)"
    [ "${_ri%% *}" -eq 0 ] && { [ $(( 0${_ri#* } & 022 )) -eq 0 ] || [ $(( 0${_ri#* } & 01000 )) -ne 0 ]; } \
        || die "untrusted or writable non-sticky root /"
    check_dir_chain "$1" "$2" "$3"; check_dir_chain "$1/bin" "$2" "$3"
    check_leaf "$1/bin/cua" "$2" "$3"
    [ "$4" -eq 1 ] || check_leaf "$1/bin/cuad" "$2" "$3"
    if [ "$5" -eq 1 ]; then
        check_dir_chain "$1/lib" "$2" "$3"; check_dir_chain "$1/lib/kmscua" "$2" "$3"
        check_leaf "$1/lib/kmscua/tablet.so" "$2" "$3"
    fi
}

check_full_sys() {
    case "$1" in ""|*"
"*) die "invalid target login name: $1" ;; esac
    printf '%s\n' "$1" | grep -Eq '^[A-Za-z_][A-Za-z0-9_.-]*\$?$' || die "invalid target login name: $1"
    _pw="$(getent passwd -- "$1" 2>/dev/null || true)"
    [ -n "$_pw" ] && [ "${_pw%%:*}" = "$1" ] || die "invalid or missing passwd login: $1"
    for _d in /etc /etc/systemd /etc/systemd/system /etc/systemd/system/cuad.service.d; do
        [ -e "$_d" ] || [ -L "$_d" ] || continue
        [ ! -L "$_d" ] && [ -d "$_d" ] || die "refusing non-directory or symlink systemd path: $_d"
        _i="$(stat -c '%u %a' "$_d")"; [ "${_i%% *}" -eq 0 ] && [ $(( 0${_i#* } & 022 )) -eq 0 ] || die "untrusted systemd dir: $_d"
    done
    check_leaf /etc/systemd/system/cuad.service 1 0
    check_leaf /etc/systemd/system/cuad.service.d/owner.conf 1 0
}

stage_publish() {
    _sdir="$(umask 077 && mktemp -d "$2/.kmscua-stage.XXXXXXXXXX")"
    eval "$1=\"\$_sdir\""
    install -m "$4" "$3" "$_sdir/$5"
    mv -f "$_sdir/$5" "$2/$5"
    rm -rf -- "$_sdir"
    eval "$1=''"
}

publish_install() {
    _pfx="$1" _ponly="$2" _wt="$3" _ttmp="$4" _cua="$5" _cuad="$6" _usr="$7" _priv="$8"
    umask 022; _euid="$(id -u)"
    [ "$_priv" -eq 0 ] || [ "$_euid" -eq 0 ] || die "privileged publish requires root"
    [ "$_ponly" -eq 1 ] || [ "$_euid" -eq 0 ] || die "full install requires root"
    check_dests "$_pfx" "$_priv" "$_euid" "$_ponly" "$_wt"
    [ "$_ponly" -eq 1 ] || check_full_sys "$_usr"
    mkdir -p "$_pfx/bin"
    [ "$_wt" -eq 0 ] || mkdir -p "$_pfx/lib/kmscua"
    exec 9<"$_pfx/bin"; flock 9
    check_dests "$_pfx" "$_priv" "$_euid" "$_ponly" "$_wt"
    stage_publish bin_stage "$_pfx/bin" "$_cua" 0755 cua
    [ "$_wt" -eq 0 ] || stage_publish tab_stage "$_pfx/lib/kmscua" "$_ttmp/tablet.so" 0644 tablet.so
    [ "$_ponly" -eq 0 ] || return 0
    stage_publish bin_stage "$_pfx/bin" "$_cuad" 0755 cuad
    getent group kmscua >/dev/null 2>&1 || groupadd --system kmscua 9<&-
    mkdir -p /etc/systemd/system/cuad.service.d; check_full_sys "$_usr"
    stage_publish unit_stage /etc/systemd/system "$here/packaging/cuad.service" 0644 cuad.service
    dropin_stage="$(umask 077 && mktemp -d /etc/systemd/system/cuad.service.d/.kmscua-owner.XXXXXXXXXX)"
    printf '[Service]\nEnvironment=KMSCUA_OWNER=%s\n' "$_usr" > "$dropin_stage/owner.conf"
    chmod 0644 "$dropin_stage/owner.conf"; mv -f "$dropin_stage/owner.conf" /etc/systemd/system/cuad.service.d/owner.conf
    systemctl daemon-reload 9<&-; systemctl enable --now cuad.service 9<&-
    _gid="$(getent group kmscua | cut -d: -f3)"
    case " $(id -G "$_usr") " in *" $_gid "*) ;; *) usermod -aG kmscua "$_usr" 9<&- ;; esac
}

if [ "${1:-}" = "--_publish" ]; then shift; [ "$#" -eq 8 ] || die "internal publish mismatch"; publish_install "$@"; exit 0; fi
while [ "$#" -gt 0 ]; do
    case "$1" in
        --private-only) private_only=1; shift ;;
        --with-tablet)  with_tablet=1; shift ;;
        --prefix)       [ "$#" -ge 2 ] || die2 "--prefix requires an argument"; prefix="$2"; prefix_explicit=1; shift 2 ;;
        --prefix=*)     prefix="${1#--prefix=}"; prefix_explicit=1; shift ;;
        -h|--help)      printf 'usage: install.sh [--private-only] [--prefix /ABS/PREFIX] [--with-tablet] [USER]\n'; exit 0 ;;
        --*)            die2 "unknown option: $1" ;;
        *)              [ -z "$user" ] || die2 "unexpected extra argument: $1"; user="$1"; shift ;;
    esac
done

case "$prefix" in *"
"*) die2 "--prefix must not contain newlines" ;; /*) ;; *) die2 "--prefix must be absolute: $prefix" ;; esac
case "/$prefix/" in */../*) die2 "--prefix must not contain ..: $prefix" ;; esac
while [ "${prefix#*//}" != "$prefix" ]; do prefix="${prefix%%//*}/${prefix#*//}"; done
while [ "$prefix" != "/" ] && [ "${prefix%/}" != "$prefix" ]; do prefix="${prefix%/}"; done
[ "$prefix" != "/" ] || die2 "--prefix cannot be /"

[ -n "$user" ] || user="${SUDO_USER:-$(id -un)}"
my_uid="$(id -u)"; need_sudo=1
if [ "$prefix_explicit" -eq 1 ] && [ "$prefix" != "/usr/local" ]; then
    [ "$private_only" -eq 1 ] && [ "$my_uid" -ne 0 ] && [ -z "${SUDO_USER:-}" ] || die2 "custom --prefix is only for unprivileged --private-only installs"
fi
if [ "$my_uid" -eq 0 ]; then need_sudo=0
elif [ "$private_only" -eq 1 ]; then
    case "$prefix" in /usr|/usr/*|/lib|/lib/*|/lib64|/lib64/*|/bin|/bin/*|/sbin|/sbin/*|/opt|/opt/*|/etc|/etc/*) ;;
    *) _p="$prefix"; while [ ! -e "$_p" ] && [ ! -L "$_p" ]; do _n="$(dirname "$_p")"; [ "$_n" != "$_p" ] || break; _p="$_n"; done
       [ -d "$_p" ] && [ -w "$_p" ] && need_sudo=0 || true ;; esac
fi
privileged=0; { [ "$need_sudo" -eq 1 ] || [ "$my_uid" -eq 0 ]; } && privileged=1
if [ "$prefix_explicit" -eq 1 ] && [ "$prefix" != "/usr/local" ] && [ "$privileged" -ne 0 ]; then
    die2 "custom --prefix is only for unprivileged --private-only installs: $prefix"
fi
if [ -n "${KMSCUA_PREBUILT_CUA:-}" ] && { [ "$private_only" -ne 1 ] || [ "$privileged" -ne 0 ]; }; then
    die2 "KMSCUA_PREBUILT_CUA is only permitted for unprivileged --private-only installs"
fi
check_dests "$prefix" "$privileged" "$my_uid" "$private_only" "$with_tablet"
[ "$private_only" -eq 1 ] || check_full_sys "$user"

if [ "$with_tablet" -eq 1 ]; then
    tablet_tmp="$(umask 077 && mktemp -d /tmp/kmscua-tablet-build.XXXXXXXXXX)"
    "$here/private-desktop/build-tablet" "$tablet_tmp/tablet.so"
fi
cua_bin="${KMSCUA_PREBUILT_CUA:-}" cuad_bin=""
if [ "$private_only" -eq 1 ]; then
    if [ -n "$cua_bin" ]; then [ -f "$cua_bin" ] && [ -x "$cua_bin" ] || die "KMSCUA_PREBUILT_CUA not executable: $cua_bin"
    else cargo build --release --locked -p cua --manifest-path "$here/Cargo.toml"; cua_bin="$here/target/release/cua"; fi
else
    git -C "$here" submodule update --init
    cargo build --release --locked -p cua -p cuad --manifest-path "$here/Cargo.toml"
    cua_bin="$here/target/release/cua" cuad_bin="$here/target/release/cuad"
fi
if [ "$need_sudo" -eq 1 ]; then
    sudo /bin/sh "$here/packaging/install.sh" --_publish "$prefix" "$private_only" "$with_tablet" "$tablet_tmp" "$cua_bin" "$cuad_bin" "$user" "$privileged"
else
    publish_install "$prefix" "$private_only" "$with_tablet" "$tablet_tmp" "$cua_bin" "$cuad_bin" "$user" "$privileged"
fi
quoted_cua="$(shell_quote "$prefix/bin/cua")"
if [ "$private_only" -eq 1 ]; then
    printf 'Installed cua under %s.\ncodex mcp add kmscua-private -- %s --backend sway:lazy mcp\n' "$prefix" "$quoted_cua"
else
    systemctl --no-pager --lines=5 status cuad.service || true
    printf 'Installed for %s. Restart an existing daemon with sudo systemctl restart cuad.\ncodex mcp add kmscua -- %s --backend kms mcp\ncodex mcp add kmscua-private -- %s --backend sway:lazy mcp\n' "$user" "$quoted_cua" "$quoted_cua"
fi
