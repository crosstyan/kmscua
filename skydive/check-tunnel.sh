#!/bin/sh
# Run as an ordinary user *inside* a dedicated Cage OpenVPN namespace.
# Start a temporary loopback proxy for the connection check only.
set -eu
case "$*" in
    "") set -- --check-proxy ;;
    --pion) set -- --pion --check-proxy ;;
    --connect) set -- --connect --check-connection ;;
    "--pion --connect") set -- --pion --connect --check-connection ;;
    *) echo "usage: check-tunnel.sh [--pion] [--connect]" >&2; exit 2 ;;
esac

if [ "$(id -u)" = 0 ] || ! ip -4 route show default | grep -q '^default dev tun0 '; then
    echo "Run unprivileged in the Cage namespace with tun0 as its default route." >&2
    exit 1
fi
here=$(cd "$(dirname "$0")/.." && pwd)
helper="$here/target/release/cua-skydive"
[ -x "$helper" ] || { echo "Build cua-skydive first." >&2; exit 1; }
export KMSCUA_SKYDIVE_STUN="${KMSCUA_SKYDIVE_STUN:?Set an IPv4 STUN destination and port}"
ip -4 route get "${KMSCUA_SKYDIVE_STUN%:*}" | grep -q 'dev tun0 ' ||
    { echo "STUN destination is outside tun0." >&2; exit 1; }

umask 077
dir=$(mktemp -d)
pid=
cleanup() {
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" || true
    fi
    for file in "$dir/config.yaml" "$dir/cache.db"; do
        if [ -f "$file" ]; then unlink "$file"; fi
    done
    rmdir "$dir"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
cat >"$dir/config.yaml" <<'CONFIG'
mixed-port: 39217
allow-lan: false
mode: direct
interface-name: tun0
ipv6: false
log-level: error
dns:
  enable: true
  ipv6: false
  nameserver:
    - https://1.1.1.1/dns-query
CONFIG
# The inner proxy sends through tun0. Cage carries that traffic over its
# existing OpenVPN connection to the upstream relay.
mihomo -d "$dir" -f "$dir/config.yaml" </dev/null >/dev/null 2>&1 &
pid=$!
sleep 1
for transport in t u; do
    ss -H -lnp"$transport" 'sport = :39217' | grep -F '127.0.0.1:39217' | grep -q "pid=$pid," ||
        { echo "Temporary proxy did not bind loopback TCP and UDP." >&2; exit 1; }
done
export KMSCUA_SKYDIVE_PROXY=127.0.0.1:39217
"$helper" "$@" </dev/null
