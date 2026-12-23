# Private Wayland desktop

Run a GUI task on its own desktop while you use the host normally. The
[launcher](../private-desktop/start) starts Sway with one headless output,
software rendering, a private session bus, and a fresh temporary home. It
only drives apps launched inside this session. It needs no DRM card, kernel
module, `uinput` device, root daemon (`cuad`), or access to your physical display.

`PrivateDesktop` (`crates/cua/src/private_desktop.rs`) is a first-class
`kmscua_mcp::Backend`. Pass global `--private <DIR>` (or set `KMSCUA_PRIVATE`)
to drive a private Sway session uniformly across every `cua` interface —
one-shot CLI verbs, the MCP stdio server, `cua live`, `cua decide`, and
`cua skydive`.

**Use trusted apps and data.** This isolates the display and input. Apps
still run under your Unix account, inherit the working directory, and can
access files and the network. The environment allowlist omits your proxy
settings. Use an isolated account, container, or VM with appropriate network
controls for untrusted workloads. Anyone with access to `control.sock` can
see and drive this desktop. Anyone with access to `preview.sock` can see it.

## Try it offline

Install Python 3.10+, Sway (including `swaymsg`), `grim`, `wtype`, and
`dbus-daemon`. The demo and test also use GTK 4 and PyGObject. On Manjaro/Arch
the packages are `python sway grim wtype dbus gtk4 python-gobject`. For a
local install, you can unpack trusted distribution packages under the
git-ignored `private-desktop/.deps/` directory, preserving the `usr/` tree.
The launcher prepends `.deps/usr/bin` to its private `PATH` and uses
`.deps/usr/lib` for shared libraries. Include the libraries Sway and
wlroots need, such as `libseat`, `libliftoff` and `libxcb-errors` if missing
from the host. The launcher downloads nothing.

From the repository root, run `private-desktop/smoke`. This starts a fresh
desktop and tests the actual GTK window, PNG dimensions, focus checks,
Unicode typing, mouse buttons, scrolling, dragging, and teardown. It sets
unusable display and bus variables in the caller to test session selection.

To test the integrated Rust controller, run
`KMSCUA_TEST_CUA=target/release/cua private-desktop/smoke`. This copies
the client beside a local [test peer](../private-desktop/test-peer) in a
temporary directory and verifies stale commands, frame freshness, and a
real saved title without credentials or network.

For an interactive test, start the launcher in one terminal:

```sh
session=$(mktemp -d /tmp/private-cua.XXXXXXXX)
echo "$session"
private-desktop/start "$session" --size 1280x720 -- private-desktop/demo
```

In another terminal, point `cua --private "$session"` (or export
`KMSCUA_PRIVATE="$session"`) at that directory:

```sh
cua --private "$session" doctor
cua --private "$session" focused
cua --private "$session" screenshot -o note.png
cua --private "$session" type 'Hello Wayland'
cua --private "$session" key Return
cua --private "$session" focused
```

The title should now be `Saved: Hello Wayland`. The demo intentionally
shows the entered note in the title for testing. Use synthetic text.

Every `cua` surface works on the same session directory:

```sh
# MCP stdio server on the private desktop
cua --private "$session" mcp

# Autonomous vision-action loop with L1 completion verification
cua live --private "$session" --execute --provider gemini --model gemini-3.8-flash \
  --decider gemini 'Type Hello in the notes field and press Enter'

# Zero-output-token visual predicate/choice decision
cua --private "$session" decide --provider gemini \
  -q saved='Does the window title start with Saved?' --json

# Optional Skydive WebRTC preview
cua skydive --private "$session" 'Preview the notes app'
```

Hardware-only verbs (`cua layout`, `cua wake`, `cua record`) exit with a clear
error when `--private` is set.

Replace `private-desktop/demo` with the command for any foreground
Wayland-native app. By default Xwayland is disabled, the application
receives a temporary home, and D-Bus service activation is disabled.
Closing the app or sending SIGTERM to the launcher stops the child process
groups, removes the temporary runtime and unlinks both sockets. The caller
owns the session directory, which must be private (mode `0700`). A forced
SIGKILL prevents cleanup. Use a new session directory after a crash.

## Paint on a private tablet

For simultaneous use on GNOME, run the painting app in the private
compositor. Keep the browser on your regular desktop. The agent has a
private pointer, keyboard and pressure-sensitive pen. You can watch its
canvas on another physical monitor without forwarding your input.

### Build and test

The optional [tablet backend](../private-desktop/tablet.c) runs inside the
headless Sway process. Use a C compiler, `pkg-config`, Wayland server headers
and the same wlroots ABI as Sway. The [build script](../private-desktop/build-tablet)
targets `wlroots-0.20`, tested with Sway 1.12 and wlroots 0.20.2. It searches
`private-desktop/.deps/usr/lib/pkgconfig` before the system packages.
Keep the matching headers, libraries and package metadata together.
Rebuild when changing wlroots.

```sh
private-desktop/build-tablet
private-desktop/smoke --tablet
```

The build produces `private-desktop/.deps/tablet.so`. Only `--tablet` loads
the helper into the private compositor. The smoke test checks pen bounds,
timing, a preview during a long stroke, disconnect cleanup and an eraser tap.

For X11 apps, add `--xwayland`. Install Xwayland and `xdotool` for X11
keyboard input. The launcher gets a new `DISPLAY` from the private Sway
process. It uses `xdotool` for focused X11 windows and `wtype` for native
Wayland windows. Run `private-desktop/smoke --tablet --xwayland` to check
both options together with a GTK 4 build that supports X11. Software
rendering can limit performance, and GTK on X11 may consume the first
scroll event to establish its baseline.

### Launch Rebelle on GNOME

Close any existing Rebelle instance first. This example reuses the current
user's Rebelle registration, settings and recovery files by passing the
host home directory to the app. Omit `HOME="$HOME"` for a temporary profile
that requires fresh registration. Save artwork outside the temporary home
if you want to keep it after shutdown.

```sh
session=$(mktemp -d /tmp/private-cua.XXXXXXXX)
echo "$session"
private-desktop/start "$session" --size 1536x864 --tablet --xwayland -- env HOME="$HOME" QT_QPA_PLATFORM=xcb rebelle8
```

In a second terminal, set `session` to the printed path. Open the viewer
and point the agent at the same directory.

```sh
private-desktop/view "$session" --monitor HDMI-A-1 --fps 5 &
cua --private "$session" doctor
cua --private "$session" mcp
```

Check for `can_pen: true` in the doctor report. Take a screenshot and
confirm the canvas location before using `pen_click` or `pen_stroke`.
Pressure, tilt, eraser, smooth curves and stroke duration are available.
Private stylus gestures currently reject keyboard modifiers. See the
[pen examples](../README.md#mcp-server-cua-mcp--xcua-mcp) for argument shapes.

## Watch the agent from GNOME

The [read-only GTK viewer](../private-desktop/view) runs on the host with
GTK 4.6+ and PyGObject. Use a resizable window or request full screen on a
specific connector.

```sh
private-desktop/view "$session" --fps 5
private-desktop/view "$session" --monitor HDMI-A-1 --fps 10
```

The viewer accepts both `HDMI-A-1` and `HDMI-1`. If the monitor is missing,
it lists available connectors. The frame rate limit is 1–15 fps, default
5. Lower it to reduce CPU use. The viewer scales the image to fit.
Agent coordinates still refer to its own screenshots. Closing the viewer
leaves the private desktop running.

Each connection to `SESSION/preview.sock` receives one PNG with the
compositor cursor requested, then EOF. The viewer sends no commands.
A separate thread handles preview connections while the control socket
executes gestures, so long strokes remain visible in progress. With no
viewer connected the launcher captures no preview frames.

## Scanout Lab

The [GTK calibration app](../private-desktop/calibrate) asks a visual
agent to match an image, wait three seconds, then enter the row stride
of the one intact image. It needs GTK 4.12+, PyGObject with Cairo support,
and Pycairo (`python-cairo` on Arch). Use a 1280 × 720 desktop at scale 1.
The test uses a synthetic framebuffer and makes no changes to DRM settings.

Run `private-desktop/smoke --calibrate` for an offline test. It launches
the app, checks the pixel matches in PNG captures, submits incorrect and
correct answers, checks the run ID, and shuts down the desktop. It never
starts a model client.

### Repeat the hosted test

For a dedicated guest on a merged-`/usr` system with bubblewrap and user
namespaces, run this from the repository root. Copy the printed session
path into a second terminal. The guest sees the private compositor tools
and a fresh socket directory. It has its own network namespace and no
host home directory. The app writes its answer key and attempts to a
separate file outside the guest.

```sh
lab=$(mktemp -d /tmp/kmscua-lab.XXXXXXXX)
session="$lab/seat"
mkdir -m 700 "$session"
echo "$session"
bwrap --unshare-all --die-with-parent \
  --ro-bind /usr /usr --ro-bind /etc/fonts /etc/fonts \
  --ro-bind /etc/passwd /etc/passwd --ro-bind /etc/group /etc/group \
  --ro-bind /etc/ld.so.cache /etc/ld.so.cache \
  --dev /dev --proc /proc --tmpfs /tmp --dir /run \
  --ro-bind "$PWD/private-desktop" /lab --bind "$session" /session \
  --symlink usr/lib /lib --symlink usr/lib /lib64 \
  --symlink usr/bin /bin --symlink usr/bin /sbin \
  --chdir /tmp --clearenv --setenv PATH /usr/bin:/bin \
  --setenv USER "$(id -un)" --setenv LANG C.UTF-8 \
  -- /lab/start /session --size 1280x720 -- /lab/calibrate > "$lab/audit.jsonl"
```

In the second terminal, confirm `cua --private "$session" focused` reports
`Scanout Lab / output`, then drive it either with `cua live --private "$session" --execute`
or with `cua skydive --private "$session" --interactive --execute --connect`
(via direct Cage L3 `--netns-tun tun0` or `KMSCUA_SKYDIVE_PROXY`):

```sh
cua --private "$session" focused
cua skydive --private "$session" --interactive --execute \
  --connect --netns-tun tun0 --macos-compat --max-actions 14 --fps 8 --seconds 60 \
  'Operate only the Scanout Lab GTK app in this private Linux Wayland session.
Complete both calibration steps yourself. Click the Select output button whose
landscape exactly matches the reference orientation. Wait for the row stride
test to appear. Find the one intact, undistorted landscape, type the number
below it into the entry, and press Enter. Use separate actions and let the screen
update after each. When Calibration passed appears, return the selected output,
stride, matching pixel count and exact Run ID in a short text label.
Do not use any other app.'
```

Ask for the padding per row and per frame in another text label. End the
session with `:stop`. In the first terminal, stop the guest with Ctrl+C
and inspect `"$lab/audit.jsonl"`. Compare the reported ID with `receipt`.
For a clean run there should be exactly one `select` and one `verify`,
both correct. Check `(stride - 1280) × 180` against the reported frame
padding. See the [two hosted results](field-notes-skydive.md#hosted-scanout-lab-2026-12-20).

## Local wire protocol (`control.sock`)

The [control client](../private-desktop/control) and `PrivateDesktop` speak to
the Unix stream socket at `SESSION/control.sock`. Each request is a JSON
array of strings followed by a write half-close. Read the reply until EOF. Its
first byte is `+` for success or `-` for a UTF-8 error message.

| Arguments after the session directory | Result |
|---|---|
| `info` | JSON with `backend`, `width`, `height` and optional `tablet: true` |
| `focus` | JSON with Sway container `id`, `pid`, `app_id`, `shell`, `title`, or `{}` without a focused app |
| `frame` | Full PNG with grim's default cursor handling |
| `move X Y` | Move the pointer |
| `click X Y [left\|middle\|right] [COUNT]` | One to three clicks |
| `drag X1 Y1 X2 Y2 [left\|middle\|right]` | A complete drag |
| `scroll X Y DX DY` | Wheel detents, positive right and down |
| `key ctrl+a` | XKB key name or chord |
| `type TEXT` | Send text to the focused app. CLI `type-stdin` reads stdin instead of argv. |
| `pen JSON` | One complete gesture, available with `--tablet` |

For `pen`, the second string contains a JSON object with boolean `eraser`
and 1–2300 precomputed `samples`. Each sample is
`[time_us,x,y,pressure,tilt_x,tilt_y]`. Time starts at zero and increases
or stays constant up to 10,000,000 microseconds. Pressure ranges from 0
to 1 and tilt from −64 to 63. The Rust client expands the user's stroke
points into these timed samples. A full client disconnect cancels the
stroke and lifts the pen.

`PrivateDesktop` dispatches `cua` CLI, MCP, and `cua live` input directly so
clicking unfocused windows or desktop surfaces works without a prior focused
window ID. Callers that want strict window-ID guarding (such as `cua skydive`)
can prefix any input command with `guard ID` (for example `["guard","5","key","Return"]`),
which fails if Sway's focused container ID changed.

Coordinates are integer pixels in the single `SWAY-1` output, starting at
`(0, 0)`. The backend rejects out-of-range points and unexpected output
geometry. It keeps a [virtual pointer](../private-desktop/pointer.py) connected
so the headless seat has pointer capability even before an app starts receiving
input. Each capture invokes `grim` on the private Wayland socket and returns
PNG bytes. This path has no hardware video encoder or per-window delivery
receipts.
