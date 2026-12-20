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
see and drive this desktop.

## Try it offline

Install Python 3.10+, Sway (including `swaymsg`), `grim`, `wtype`, and
`dbus-daemon`. The demo and test also use GTK 4 and PyGObject. On Manjaro/Arch
the packages are `python sway grim wtype dbus gtk4 python-gobject`. For a
local install, the launcher also looks in `private-desktop/.deps/usr/bin`
and `private-desktop/.deps/usr/lib`. The launcher downloads nothing.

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
Wayland-native app. Xwayland is disabled. The application receives a
temporary home, and D-Bus service activation is disabled. Closing the app
or sending SIGTERM to the launcher stops the child process groups, removes
the temporary runtime, and unlinks the control socket. The caller owns the
session directory, which must be private (mode `0700`). A forced SIGKILL
prevents cleanup; use a new session directory after a crash.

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
(via direct Cage L3 `--netns-tun tun0` or an [SSH exit](skydive-exit.md)):

```sh
cua --private "$session" focused
cua skydive --private "$session" --interactive --execute \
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
padding. See the [two hosted results](field-notes-skydive.md#hosted-scanout-lab-2026-12-20).

## Local wire protocol (`control.sock`)

The [control client](../private-desktop/control) and `PrivateDesktop` speak to
a single Unix stream socket at `SESSION/control.sock`. Each request is a JSON
array of strings followed by a write half-close. Read the reply until EOF. Its
first byte is `+` for success or `-` for a UTF-8 error message.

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
| `type TEXT` | Send Unicode text to the virtual keyboard (`wtype`). CLI `type-stdin` reads stdin instead of argv. |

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
PNG bytes. This path has no hardware video encoder, per-window delivery
receipts, or live desktop viewer.
