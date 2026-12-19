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
