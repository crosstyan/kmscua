# Virtual KMS

**Maintenance tier:** Tier 2 ([all backends](backends.md)) — supported secondary backend for DRM/uinput verification and LAN-streamable off-screen desktops via `kmscast-lan`.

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

[Install the physical daemon](../README.md#physical-kms) first. Pin `--device /dev/dri/by-path/...` on physical `cuad.service` when `vkms` is loaded at boot (default `cuad` auto-detect also prefers active non-`vkms` cards when `--device` and `--seat` are both unset). The [virtual installer](../packaging/virtual/install.sh) loads vkms at boot, installs udev rules and enables two services. Without a packaged module it builds an out-of-tree module targeting [Jetson L4T](../kernel/vkms/fetch.sh). Check kernel and DRM header compatibility first.

```sh
packaging/virtual/install.sh
systemctl status "kmscua-virtual-weston@$USER.service" cuad-virtual.service
```

On Jetson L4T 5.15.148 with the DRM 5.18 backport, use `packaging/virtual/install.sh "$USER" 5.18.19` for the initial source fetch.

## Session

Keep the user's `XDG_RUNTIME_DIR`. Use `--backend virtual` (defaults to `/run/kmscua-virtual/cuad/cuad.sock`, reporting `"backend": "virtual", "tier": 2` in `doctor`), or pass `virtual:<socket>` / legacy `KMSCUA_SOCKET`:

```sh
unset KMSCUA_PRIVATE KMSCUA_SOCKET DISPLAY XAUTHORITY WAYLAND_SOCKET SWAYSOCK
export WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0
weston-terminal &
cua --backend virtual doctor
cua --backend virtual status
cua --backend virtual displays
cua --backend virtual wake
cua --backend virtual screenshot -o virtual.png
codex mcp add virtual --env WAYLAND_DISPLAY="$WAYLAND_DISPLAY" -- \
  env -u DISPLAY -u XAUTHORITY -u WAYLAND_SOCKET -u SWAYSOCK -u KMSCUA_PRIVATE -u KMSCUA_SOCKET \
  /usr/local/bin/cua --backend virtual mcp
```

**Verify `seat-kmscua` and `Virtual-1` before sending input.** `SessionPolicy` automatically isolates `cua` on non-`seat0` daemons from ambient `seat0` GNOME D-Bus, handedness and AT-SPI. The tested NVIDIA Weston build lacks Xwayland. The vkms cursor plane and pen delivery are unverified here.

### Browser profiles on a shared account

Because `seat-kmscua` shares the Unix user's `$HOME`, launching Chrome or Chromium without a dedicated `--user-data-dir` forwards URLs to an existing `seat0` browser via `SingletonSocket` (and over SSH `XDG_SESSION_TYPE=tty` prevents automatic Wayland selection). Allocate one `0700` profile directory per independent browser session and isolate its session bus with `dbus-run-session --`:

```sh
profile=$(umask 077 && mktemp -d /tmp/kmscua-browser.XXXXXXXXXX) || exit 1
[ -n "$profile" ] || exit 1
[ -d "$profile" ] || exit 1
env -u DISPLAY -u XAUTHORITY -u WAYLAND_SOCKET -u SWAYSOCK -u KMSCUA_PRIVATE -u CHROME_USER_DATA_DIR \
    WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0 \
    dbus-run-session -- /usr/bin/google-chrome-stable --ozone-platform=wayland \
    --user-data-dir="$profile" --no-first-run --no-default-browser-check \
    --start-maximized about:blank </dev/null >&2 &
browser=$!

# When finished, stop the wrapper and remove "$profile" only after a literal fixed-string scan confirms zero matching processes:
kill -TERM "$browser" 2>/dev/null || true
wait "$browser" 2>/dev/null || true
ps_rc=0
ps_out=$(ps -eww -o args=) || ps_rc=$?
grep_rc=0
if [ "$ps_rc" -eq 0 ]; then
  printf '%s\n' "$ps_out" | grep -Fq -- "--user-data-dir=$profile" || grep_rc=$?
fi
if ! kill -0 "$browser" 2>/dev/null && [ "$ps_rc" -eq 0 ] && [ "$grep_rc" -eq 1 ]; then
  rm -rf -- "$profile"
else
  printf 'retaining browser profile (exit unconfirmed): %s\n' "$profile" >&2
fi
```

On Ubuntu 24.04+ with AppArmor unprivileged user-namespace restrictions, inspect kernel audit denials for the packaged browser executable and review a package-scoped AppArmor profile granting `userns` rather than disabling AppArmor globally or passing `--no-sandbox`.

## Stop

```sh
codex mcp remove virtual
sudo systemctl stop cuad-virtual.service "kmscua-virtual-weston@$USER.service"
```
