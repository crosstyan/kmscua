#!/bin/sh
# Build and install kmscua: cuad (root daemon) + cua (client/MCP).
# Usage: [KMSCUA_SKYDIVE=1] packaging/install.sh [user-to-add-to-group]
set -eu
here="$(cd "$(dirname "$0")/.." && pwd)"
user="${1:-${SUDO_USER:-$(id -un)}}"

git -C "$here" submodule update --init

set --
skydive="${KMSCUA_SKYDIVE:-0}"
if [ "$skydive" = 1 ]; then
    set -- "$@" --features cua/live-stream
fi
cargo build --release --locked -p cua -p cuad --manifest-path "$here/Cargo.toml" "$@"
if [ "$skydive" = 1 ]; then
    cargo build --release --locked --manifest-path "$here/skydive/Cargo.toml"
fi

# Public entry points in /usr/local/bin; internal helpers in /usr/local/libexec/kmscua.
libexec=/usr/local/libexec/kmscua
sudo install -m755 "$here/target/release/cuad" /usr/local/bin/cuad
sudo install -m755 "$here/target/release/cua" /usr/local/bin/cua
if [ "$skydive" = 1 ]; then
    sudo install -d "$libexec"
    sudo install -m755 "$here/overlay/kmscua-overlay" "$libexec/kmscua-overlay"
    sudo install -m755 "$here/skydive/target/release/cua-skydive" "$libexec/cua-skydive"
    sudo rm -f /usr/local/bin/cua-skydive /usr/local/bin/kmscua-overlay
    sudo rm -f "$libexec"/cua-pion "$libexec"/cua-pion-ssh "$libexec"/cua-pion-exit-v1 \
        /usr/local/bin/cua-pion /usr/local/bin/cua-pion-ssh /usr/local/bin/cua-pion-exit-v1
    sudo install -d /usr/local/share/doc/kmscua
    sudo install -m644 "$here/LICENSE" "$here/skydive/LICENSE.opendyv" \
        "$here/skydive/NOTICE.opendyv" "$here/skydive/LICENSE.openh264" \
        /usr/local/share/doc/kmscua/
fi
getent group kmscua >/dev/null || sudo groupadd --system kmscua
sudo usermod -aG kmscua "$user"
sudo install -m644 "$here/packaging/cuad.service" /etc/systemd/system/cuad.service
sudo mkdir -p /etc/systemd/system/cuad.service.d
printf "[Service]\nEnvironment=KMSCUA_OWNER=%s\n" "$user" | sudo tee /etc/systemd/system/cuad.service.d/owner.conf >/dev/null
sudo systemctl daemon-reload
sudo systemctl enable --now cuad.service
sleep 2
sudo systemctl --no-pager --lines=5 status cuad.service || true

cat <<EOF

Installed. '$user' was added to group kmscua; a new login (or 'sg kmscua -c "cua doctor"')
is needed before the socket is reachable from an existing shell.

MCP registration, Claude Code:
  claude mcp add kmscua -- /usr/local/bin/cua mcp
Codex (~/.codex/config.toml):
  [mcp_servers.kmscua]
  command = "/usr/local/bin/cua"
  args = ["mcp"]
EOF
