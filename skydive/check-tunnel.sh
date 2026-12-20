#!/bin/sh
# Run as an ordinary user *inside* a dedicated Cage L3 TUN namespace.
# Uses cua-skydive --netns-tun tun0 directly without a temporary inner proxy.
set -eu
case "$*" in
    "") set -- --check-proxy ;;
    --pion) set -- --pion --check-proxy ;;
    --connect) set -- --connect --check-connection ;;
    "--pion --connect") set -- --pion --connect --check-connection ;;
    *) echo "usage: check-tunnel.sh [--pion] [--connect]" >&2; exit 2 ;;
esac

if [ "$(id -u)" = 0 ] || ! ip -4 route show default | grep -Eq '^default dev tun0( |$)'; then
    echo "Run unprivileged in the Cage namespace with tun0 as its default route." >&2
    exit 1
fi

here=$(cd "$(dirname "$0")/.." && pwd)
helper=
for candidate in \
    "${KMSCUA_LIBEXEC_DIR:+${KMSCUA_LIBEXEC_DIR}/cua-skydive}" \
    "$here/target/release/cua-skydive" \
    /usr/local/libexec/kmscua/cua-skydive \
    /usr/libexec/kmscua/cua-skydive; do
    if [ -n "$candidate" ] && [ -x "$candidate" ]; then
        helper="$candidate"
        break
    fi
done
[ -n "$helper" ] || { echo "Build or install cua-skydive first." >&2; exit 1; }

export KMSCUA_SKYDIVE_STUN="${KMSCUA_SKYDIVE_STUN:?Set an IPv4 STUN destination and port}"
ip -4 route get "${KMSCUA_SKYDIVE_STUN%:*}" | grep -Eq '(^| )dev tun0( |$)' ||
    { echo "STUN destination is outside tun0." >&2; exit 1; }

exec "$helper" --netns-tun tun0 "$@" </dev/null
