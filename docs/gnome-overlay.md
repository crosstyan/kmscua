# GNOME Wayland overlay

The [Shell extension](../overlay/kmscua@kmscua.local) draws guidance and
action highlights on one physical monitor and adds Pause, Resume, and Stop
controls. An unprivileged [bridge](../overlay/kmscua-overlay) connects the
shared controller (`crates/cua/src/live/overlay.rs`) to GNOME Shell over the
user's session bus for both `cua live --overlay controls|ink` and
`cua skydive --overlay controls|ink`. Neither component reads the desktop or
injects input; only the bar buttons accept pointer events.

`packaging/install.sh` (with `KMSCUA_LIVE=1` or `KMSCUA_SKYDIVE=1`) installs
the bridge to `/usr/local/libexec/kmscua/kmscua-overlay`. `cua` resolves it
via `KMSCUA_LIBEXEC_DIR` → sibling of `cua` → `/usr/local/libexec/kmscua/kmscua-overlay`
→ `/usr/libexec/kmscua/kmscua-overlay`.

**KMS can capture everything GNOME draws.** Full `ink` mode can send guidance,
subtitles, and controls back to the model. For controls alone, set
`--overlay controls` (`controls_only: true`), which omits the canvas and (in
`cua skydive`) masks the top 12% of the selected monitor in the video sender.
The extension itself does no masking. A button event can come from a virtual
input device; keep control authorization independent of the UI.

## Install for GNOME Shell 51

Run as the desktop user from the repository root. Install GNOME Shell's
`gnome-extensions` tool and Python 3 with PyGObject including GLibUnix
(`python-gobject` on Arch). Review the extension before enabling it since
its JavaScript runs inside the compositor.

```sh
gnome-extensions pack --force --extra-source=scene.js overlay/kmscua@kmscua.local
gnome-extensions install --force kmscua@kmscua.local.shell-extension.zip
```

Log out and back in on Wayland, then enable and inspect the extension.

```sh
gnome-extensions enable kmscua@kmscua.local
gnome-extensions info kmscua@kmscua.local
```

To remove it, run `gnome-extensions uninstall kmscua@kmscua.local`.

## Preview without sharing a screen

This example requires a 16∶9 primary monitor. Change the video dimensions
to match your aspect ratio. Closing stdin removes the overlay.

```sh
{
  echo '{"type":"monitor","connector":"primary","width":1280,"height":720}'
  echo '{"type":"status","text":"Preview","paused":false}'
  echo '{"type":"label","text":"Preview only"}'
  echo '{"type":"rect","id":"box","x":380,"y":240,"width":180,"height":100}'
  echo '{"type":"arrow","x":700,"y":380,"end_x":560,"end_y":320}'
  echo '{"type":"ink","points":[[400,360],[455,350],[550,355]]}'
  sleep 5
  echo '{"type":"clear","id":"box"}'
  sleep 2
} | /usr/local/libexec/kmscua/kmscua-overlay --ack
```

(From a repository checkout, run `overlay/kmscua-overlay --ack`.)

## Controller protocol

Send newline-terminated UTF-8 JSON objects of at most 16,384 bytes each.
Start with a single `monitor` naming the DRM connector, such as `DP-1`,
or `primary`. Include integer video dimensions up to 16384. The extension
looks up the connector in Mutter and scales the whole frame into that
monitor's logical rectangle. It rejects missing monitors, logical sizes
below 320 × 360, and aspect ratio differences of 2% or more. Cropped,
letterboxed, or independently rotated video needs its own mapping.

* Wait for `ready` before sending anything else. With `--ack`, the bridge
  also prints `ok` once per subsequent update accepted by Shell. Repaint
  can occur later.
* Read stdout concurrently for `pause`, `resume`, and `stop` lines.
  Confirm pause state with a `status` update containing `text` and a
  boolean `paused`. The controller owns the actual state transition.
* `"controls_only":true` on the first line omits the canvas and allows
  only `status` and `clear`. In full mode, shapes use finite frame pixel
  coordinates from the upper left, including the outer edges. Rectangles
  must fit and have positive dimensions. Ink accepts 2–512 pairs.
* Add both `x` and `y` for a positioned label. An unpositioned label
  replaces the previous subtitle. Text is plain, limited to 2048 UTF-16
  units for labels and 160 for status. No markup or file loading is supported.
* A string `id` of 1–256 UTF-16 units replaces the same shape. `clear`
  removes that ID or, without an ID, all annotations. The canvas retains
  up to 64 shapes, evicting the oldest first.

Treat Stop, unexpected EOF, and bridge errors as reasons to end the
session. The extension accepts one session-bus sender at a time. Any
local peer with session-bus access can claim an idle overlay. A client
disconnect clears the UI. Locking, disabling the extension, or changing the
monitor layout ends the current connection. Revalidate display consent
before reconnecting.

## Tests

```sh
gjs -m overlay/tests/scene.js
overlay/tests/headless.sh
```

The second test uses bubblewrap, private D-Bus daemons, a temporary home,
and a headless GNOME Shell 51 with a software-rendered virtual monitor.
It requires user namespaces and a merged `/usr` layout. It checks both
bridge modes, connector selection, ownership, cleanup, bar geometry, and
the button signals without touching the host session or generating
input events. Missing system services can produce warnings in the sandbox.
