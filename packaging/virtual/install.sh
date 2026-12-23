#!/bin/sh
set -eu
here="$(cd "$(dirname "$0")/../.." && pwd)"
user="${1:-${SUDO_USER:-$(id -un)}}"
ver="${2:-}"

if ! /sbin/modinfo vkms >/dev/null 2>&1; then
  [ -f "$here/kernel/vkms/drivers/gpu/drm/vkms/vkms_drv.c" ] || "$here/kernel/vkms/fetch.sh" $ver
  make -C "$here/kernel/vkms"
  sudo make -C "$here/kernel/vkms" install
fi
echo vkms | sudo tee /etc/modules-load.d/kmscua-vkms.conf >/dev/null
sudo /sbin/modprobe vkms

sudo install -m644 "$here/packaging/virtual/72-kmscua-virtual.rules" /etc/udev/rules.d/
sudo udevadm control --reload

sudo mkdir -p /usr/local/lib/kmscua
shim=$(mktemp)
trap 'rm -f "$shim"' EXIT
gcc -shared -fPIC -O2 -o "$shim" "$here/packaging/virtual/libseat-nonblock.c" -ldl
sudo install -m644 "$shim" /usr/local/lib/kmscua/libseat-nonblock.so

sudo mkdir -p /etc/kmscua
sudo install -m644 "$here/packaging/virtual/weston.ini" /etc/kmscua/weston-virtual.ini
sudo install -m755 "$here/packaging/virtual/kmscua-weston.sh" /usr/local/bin/kmscua-weston.sh
sudo install -m644 "$here/packaging/virtual/kmscua-virtual-weston@.service" /etc/systemd/system/
sudo install -m644 "$here/packaging/virtual/cuad-virtual.service" /etc/systemd/system/
sudo mkdir -p /etc/systemd/system/cuad-virtual.service.d
printf "[Service]\nEnvironment=KMSCUA_OWNER=%s\n" "$user" | sudo tee /etc/systemd/system/cuad-virtual.service.d/owner.conf >/dev/null
sudo systemctl daemon-reload
sudo systemctl enable --now "kmscua-virtual-weston@$user.service"
sleep 2
sudo systemctl enable --now cuad-virtual.service
sleep 3
systemctl --no-pager --lines=3 status "kmscua-virtual-weston@$user.service" cuad-virtual.service || true

cat <<MSG

Virtual desktop up. For apps and for cua:
  export WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0
  export KMSCUA_SOCKET=/run/kmscua-virtual/cuad/cuad.sock
  cua screenshot -o virt.png

codex mcp add virtual --env KMSCUA_SOCKET=/run/kmscua-virtual/cuad/cuad.sock \\
    --env WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0 -- /usr/local/bin/cua mcp
MSG
