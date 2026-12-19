# Private Wayland desktop

Run a GUI task on its own desktop while you use the host normally. The
[launcher](../private-desktop/start) starts Sway with one headless output,
software rendering, a private session bus and a fresh temporary home. It
only drives apps launched inside this session. It needs no DRM card, kernel
module, uinput device, root daemon or access to your current display.

**Use trusted apps and data.** This isolates the display and input. Apps
still run under your Unix account, inherit the working directory and can
access files and the network. The environment allowlist also omits your
proxy settings. Use an isolated account, container or VM with appropriate
network controls for untrusted workloads. Anyone with access to
`control.sock` can see and drive this desktop.

## Try it offline

Install Python 3.10+, Sway (including `swaymsg`), `grim`, `wtype` and
`dbus-daemon`. The demo and test also use GTK 4 and PyGObject. On Manjaro
the packages are `python sway grim wtype dbus gtk4 python-gobject`. For a
local install, the launcher also looks in `private-desktop/.deps/usr/bin`
and `private-desktop/.deps/usr/lib`. The launcher downloads nothing.

From the repository root, run `private-desktop/smoke`. This starts a fresh
desktop and tests the actual GTK window, PNG dimensions, focus checks,
Unicode typing, mouse buttons, scrolling, dragging and teardown. It sets
unusable display and bus variables in the caller to test session selection.

To test the integrated Rust controller, run
`KMSCUA_TEST_CUA=target/release/cua private-desktop/smoke`. This copies
the client beside a local [test peer](../private-desktop/test-peer) in a
temporary directory. The test checks stale commands, the frame requirement,
the action budget and a real saved title. It uses no credentials or network.

For an interactive test start the launcher in one terminal.

```sh
session=$(mktemp -d /tmp/private-cua.XXXXXXXX)
echo "$session"
private-desktop/start "$session" --size 1280x720 -- private-desktop/demo
```

In another terminal set `session` to that directory. Wait for `focus` to
report a window titled `Private notes`. The centered text field starts with
keyboard focus.

```sh
private-desktop/control "$session" focus
printf '%s' 'Hello Wayland' | private-desktop/control "$session" type-stdin
private-desktop/control "$session" key Return
private-desktop/control "$session" focus
private-desktop/control "$session" frame > note.png
target/release/cua skydive --private "$session" 'Preview the notes app'
```

The title should now be `Saved: Hello Wayland`. The demo intentionally
shows the entered note in the title for testing. Use synthetic text.

Replace `private-desktop/demo` with the command for any foreground
Wayland-native app. Xwayland is disabled. The application receives a
temporary home, and D-Bus service activation is disabled. Closing the app
or sending SIGTERM to the launcher stops the child process groups, removes
the temporary runtime and unlinks the control socket. The caller owns the
session directory, which must be private (mode 0700). A forced SIGKILL
prevents cleanup. Use a new session directory after a crash.

## Scanout Lab

The [GTK calibration app](../private-desktop/calibrate) asks a visual
agent to match an image, wait three seconds, then enter the row stride
of the one intact image. It needs GTK 4.12+, PyGObject with Cairo support
and Pycairo (`python-cairo` on Arch). Use a 1280 × 720 desktop at scale 1.
The test uses a synthetic framebuffer. It makes no changes to DRM settings.

Run `private-desktop/smoke --calibrate` for an offline test. It launches
the app, checks the pixel matches in PNG captures, submits incorrect and
correct answers, checks the run ID and shuts down the desktop. It never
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

In the second terminal, set `session` to that path. Follow the
[exit setup](skydive-exit.md) to configure `alias_name`, the proxy
and the exit address. Confirm that `focus` reports `Scanout Lab / output`.
Keep the app log separate from the model prompt.

**This command consumes ChatGPT usage, shares guest video through the
trusted exit and permits up to 14 input attempts in the guest.**
`--macos-compat` declares macOS to the service. The session context
identifies Linux and Sway.

```sh
private-desktop/control "$session" focus
target/release/cua skydive --private "$session" --interactive --execute \
  --connect --exit "$alias_name" --macos-compat --max-actions 14 --fps 8 --seconds 60 \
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
padding. See the [two hosted results](live-session.md#hosted-scanout-lab).

## Local interface

The [control client](../private-desktop/control) speaks to a single Unix
stream socket at `SESSION/control.sock`. Each request is a JSON array of
strings followed by a write half-close. Read the reply until EOF. Its first
byte is `+` for success or `-` for a UTF-8 error message. The client strips
that byte, prints the result and exits nonzero on failure. A native caller
can connect directly to avoid launching a Python process per frame.

| Arguments after the session directory | Result |
|---|---|
| `info` | JSON with `backend`, `width`, `height` |
| `focus` | JSON with Sway container `id`, `pid`, `app_id`, `title`, or `{}` without a focused app |
| `frame` | Full PNG, no cursor |
| `move X Y` | Move the pointer |
| `click X Y [left\|middle\|right] [COUNT]` | One to three clicks |
| `drag X1 Y1 X2 Y2 [left\|middle\|right]` | A complete drag |
| `scroll X Y DX DY` | Wheel detents, positive right and down |
| `key ctrl+a` | XKB key name or chord |
| `type TEXT` | Send text to the virtual keyboard. CLI `type-stdin` reads the text from stdin instead of argv. |

For input, prefix the command with `guard ID` to check the current focused
window immediately before dispatch. For instance, if `focus` returned ID 5,
send `["guard","5","key","Return"]`. A stale ID fails the command. Window IDs
are local to one Sway instance. Focus can still change during the gesture,
and a click can intentionally target a different window. An `OK` reply
confirms dispatch only. Check a new frame or query focus to verify effects.

Coordinates are integer pixels in the single output, starting at (0, 0).
The backend rejects out-of-range points and unexpected output geometry.
It keeps a [virtual pointer](../private-desktop/pointer.py) connected so
the headless seat has pointer capability even before an app starts
receiving input. The virtual keyboard uses `wtype`. Each capture invokes
`grim` on the private Wayland socket and returns PNG bytes. This path has
no hardware video encoder, per-window delivery receipts or desktop viewer.
