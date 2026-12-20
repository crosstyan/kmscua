#!/bin/sh
# Build and install kmscua: cuad (root daemon) + cua (client/MCP).
# Usage: [KMSCUA_LIVE=1] [KMSCUA_SKYDIVE=1] [KMSCUA_PION=1] packaging/install.sh [user-to-add-to-group]
set -eu
here="$(cd "$(dirname "$0")/.." && pwd)"
user="${1:-${SUDO_USER:-$(id -un)}}"

git -C "$here" submodule update --init

# Jetson (L4T): add the zero-copy recorder (feature cuad/jetson), which needs the Jetson
# Multimedia API headers. KMSCUA_NO_JETSON=1 builds without it.
set -- # Cargo feature arguments
mmapi="${JETSON_MMAPI_INCLUDE:-/usr/src/jetson_multimedia_api/include}"
if [ -z "${KMSCUA_NO_JETSON:-}" ] && { [ -e /etc/nv_tegra_release ] ||
    tr '\0' '\n' </proc/device-tree/compatible 2>/dev/null | grep -q '^nvidia,tegra'; }; then
    if [ -e "$mmapi/nvbufsurface.h" ]; then
        set -- "$@" --features cuad/jetson
        echo "Jetson detected: building with the zero-copy recorder (cuad/jetson)."
    else
        echo "Jetson detected, but $mmapi/nvbufsurface.h is missing (package" \
            "nvidia-l4t-jetson-multimedia-api); recording will use GStreamer." >&2
    fi
fi
live="${KMSCUA_LIVE:-0}"
skydive="${KMSCUA_SKYDIVE:-0}"
pion="${KMSCUA_PION:-0}"
if [ "$pion" = 1 ]; then skydive=1; fi
if [ "$live" = 1 ] || [ "$skydive" = 1 ]; then
    set -- "$@" --features cua/live-stream
fi
cargo build --release --manifest-path "$here/Cargo.toml" "$@"
if [ "$skydive" = 1 ]; then
    cargo build --release --locked --manifest-path "$here/skydive/Cargo.toml"
fi
if [ "$pion" = 1 ]; then
    (cd "$here/skydive/pion" && CGO_ENABLED=0 go build -mod=readonly -o "$here/target/release/cua-pion" .)
    "$here/skydive/exit/build.sh" "$here/target/release"
fi
if [ "$live" = 1 ]; then
    (cd "$here/worker" && CGO_ENABLED=0 go build -o "$here/target/release/cua-planner" .)
fi

# Public entry points in /usr/local/bin; internal helpers in /usr/local/libexec/kmscua.
libexec=/usr/local/libexec/kmscua
sudo install -m755 "$here/target/release/cuad" /usr/local/bin/cuad
sudo install -m755 "$here/target/release/cua" /usr/local/bin/cua
if [ "$skydive" = 1 ] || [ "$live" = 1 ]; then
    sudo install -d "$libexec"
    sudo install -m755 "$here/overlay/kmscua-overlay" "$libexec/kmscua-overlay"
    sudo rm -f /usr/local/bin/kmscua-overlay
fi
if [ "$skydive" = 1 ]; then
    sudo install -m755 "$here/skydive/target/release/cua-skydive" "$libexec/cua-skydive"
    sudo rm -f /usr/local/bin/cua-skydive /usr/local/bin/kmscua-overlay
    if [ "$pion" = 1 ]; then
        for name in cua-pion cua-pion-ssh cua-pion-exit-v1; do
            sudo install -m755 "$here/target/release/$name" "$libexec/$name"
        done
        sudo rm -f /usr/local/bin/cua-pion /usr/local/bin/cua-pion-ssh /usr/local/bin/cua-pion-exit-v1
    fi
    sudo install -d /usr/local/share/doc/kmscua
    sudo install -m644 "$here/LICENSE" "$here/skydive/LICENSE.opendyv" \
        "$here/skydive/NOTICE.opendyv" "$here/skydive/LICENSE.openh264" \
        /usr/local/share/doc/kmscua/
fi
if [ "$live" = 1 ]; then
    sudo install -m755 "$here/target/release/cua-planner" "$libexec/cua-planner"
    sudo rm -f /usr/local/bin/cua-planner
    sudo install -d /usr/local/share/doc/kmscua
    sudo install -m644 "$here/LICENSE" "$here/worker/LICENSE.divemakeup" \
        "$here/worker/NOTICE.md" /usr/local/share/doc/kmscua/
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
