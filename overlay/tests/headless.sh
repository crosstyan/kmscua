#!/bin/sh
# Exercise the real Shell and bridge on a virtual display, never the host session.
set -eu
overlay=$(cd "$(dirname "$0")/.." && pwd)
exec bwrap --unshare-all --die-with-parent \
  --ro-bind /usr /usr --ro-bind /etc/fonts /etc/fonts --ro-bind /etc/passwd /etc/passwd \
  --ro-bind /etc/group /etc/group --dev /dev --proc /proc --tmpfs /tmp \
  --dir /run --ro-bind "$overlay" /overlay --symlink usr/lib /lib --symlink usr/lib /lib64 \
  --symlink usr/bin /bin --symlink usr/bin /sbin --chdir /tmp --clearenv \
  --setenv PATH /usr/bin --setenv HOME /tmp/home --setenv XDG_RUNTIME_DIR /tmp/runtime \
  --setenv LANG C.UTF-8 --setenv XDG_SESSION_TYPE wayland --setenv XDG_CURRENT_DESKTOP GNOME \
  --setenv LIBGL_ALWAYS_SOFTWARE 1 --setenv DBUS_SYSTEM_BUS_ADDRESS unix:path=/tmp/system \
  -- /usr/bin/dbus-run-session -- /bin/sh -eu <<'SCRIPT'
mkdir -p "$HOME/.local/share/gnome-shell/extensions"
cp -r /overlay/kmscua@kmscua.local "$HOME/.local/share/gnome-shell/extensions/"
extension="$HOME/.local/share/gnome-shell/extensions/kmscua@kmscua.local"
mv "$extension/extension.js" "$extension/overlay.js"
cp /overlay/tests/verify.js "$extension/extension.js"
mkdir -m700 "$XDG_RUNTIME_DIR"
dbus-daemon --session --fork --address="$DBUS_SYSTEM_BUS_ADDRESS" --nopidfile
gsettings set org.gnome.shell enabled-extensions "['kmscua@kmscua.local']"
gsettings set org.gnome.shell disable-user-extensions false
gnome-shell --headless --wayland --virtual-monitor=1280x720 --no-x11 >/tmp/log 2>&1 &
shell_pid=$!
trap 'if [ "$?" != 0 ]; then cat /tmp/log; fi; kill "$shell_pid" || true' EXIT
gdbus wait --session --timeout 10 org.gnome.Shell
gnome-extensions info kmscua@kmscua.local
timeout 15 python3 /overlay/tests/bridge.py
! grep -E 'JS ERROR|Gjs-CRITICAL|kmscua@' /tmp/log
SCRIPT
