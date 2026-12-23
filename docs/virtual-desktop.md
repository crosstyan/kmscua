# Virtual KMS

| Layer | Device or process |
|---|---|
| Kernel | `vkms`, virtual DRM card and scanout |
| Compositor | Weston with pixman, `seat-kmscua`, `wayland-0` |
| Capture | Second `cuad`, `/dev/dri/by-path/platform-vkms-card` |
| Input | `uinput` devices named `kmscua@seat-kmscua …`, routed by [udev](../packaging/virtual/72-kmscua-virtual.rules) |
| Persistence | System services and `/var/lib/kmscua-virtual/layout.json` |
| Host dependencies | `uinput`, Weston, libseat, compiler, systemd, sudo |

Use this for DRM capture, udev input routing and long-running compositor tests. For a temporary desktop with a viewer or pressure-sensitive painting use [private Sway](private-desktop.md). For an X11 test use [Xvfb](../README.md#xvfb).

## Setup

[Install the physical daemon](../README.md#physical-kms) first. The [virtual installer](../packaging/virtual/install.sh) loads vkms at boot, installs udev rules and enables two services. Without a packaged module it builds an out-of-tree module targeting [Jetson L4T](../kernel/vkms/fetch.sh). Check kernel and DRM header compatibility first.

```sh
packaging/virtual/install.sh
systemctl status "kmscua-virtual-weston@$USER.service" cuad-virtual.service
```

On Jetson L4T 5.15.148 with the DRM 5.18 backport, use `packaging/virtual/install.sh "$USER" 5.18.19` for the initial source fetch.

## Session

Keep the user's `XDG_RUNTIME_DIR`. Set both sockets explicitly for the client and harness.

```sh
unset KMSCUA_PRIVATE DISPLAY SWAYSOCK
export WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0
export KMSCUA_SOCKET=/run/kmscua-virtual/cuad/cuad.sock
weston-terminal &
cua displays
cua screenshot -o virtual.png
codex mcp add virtual --env WAYLAND_DISPLAY="$WAYLAND_DISPLAY" --env KMSCUA_SOCKET="$KMSCUA_SOCKET" -- /usr/local/bin/cua mcp
```

**Verify `Virtual-1` and the terminal before sending input.** Session D-Bus and AT-SPI can still report GNOME focus. The tested NVIDIA Weston build lacks Xwayland. The vkms cursor plane and pen delivery are unverified here.

## Stop

```sh
codex mcp remove virtual
sudo systemctl stop cuad-virtual.service "kmscua-virtual-weston@$USER.service"
```
