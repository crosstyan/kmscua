# Skydive on Linux

Use one session to ask “Show me where to click”, try the step yourself,
then ask “Did that work?” The controller keeps sending video while you
type follow-ups. It can show guidance on GNOME, drive a dedicated test
desktop, or handle a GUI task in the background on a private compositor.
The model runs remotely. Audio devices are never opened.

## Start locally

[Build the client and helper](../README.md#direct-skydive-sessions).
These commands use a local simulator. It acknowledges instructions and
displays numbered labels. It has no model or ChatGPT sign-in.

```sh
bin=target/release
"$bin/cua" skydive --synthetic --interactive 'Describe the square'
```

Type one line per instruction. The most recent unsent correction wins.
Keep stdin open. Interactive sessions last up to five minutes, including
time spent paused. Use `--seconds` for a shorter session.

| Control | Effect |
|---|---|
| A new line of text | Invalidate old work and submit the correction with a fresh frame. |
| `:pause` | Suspend new video frames and input. A frame in flight may already be shared. |
| `:resume` | Resume video. Input remains disarmed until a new instruction is accepted. |
| `:resume show the second result` | Resume with a replacement instruction. |
| `:stop` or EOF | Stop the local helper and end the session. |

An interactive task-finish event ends the current task and disarms input.
A service hangup, session closure, failed safety check or unsupported
confirmation ends the session. The service may impose a shorter lifetime.

## Connect through a trusted exit

The [exit setup](skydive-exit.md) covers deployment and the four required
environment variables. Use a trusted SSH alias and a loopback SOCKS5 relay.
The workstation handles ChatGPT sign-in and signaling through a local
proxy. The pinned exit handles WebRTC and sees the video, prompts and
events. An exit failure ends the attempt. There is no direct fallback.

```sh
"$bin/cua-skydive" --pion --exit "$alias_name" --check-proxy
```

This check verifies the exit mapping with STUN. It needs no sign-in.
**All examples below with `--connect` use the Codex ChatGPT sign-in,
share video and may consume account usage.** The unofficial service
[rejected Linux](live-session.md#isolating-the-platform-rejection) during
testing. `--macos-compat` explicitly declares macOS on the wire.
`--gnome` describes the actual Linux environment separately in the
session context. The private backend supplies its own Sway context.

## Live GNOME guidance

Install the [Shell 51 extension](gnome-overlay.md) as the desktop user.
For a repository build, place the bridge beside `cua`. Select the primary
connector from `cua displays` and verify the
[stream grant and seat checks](../README.md#live-planner).

```sh
install -m755 overlay/kmscua-overlay "$bin/kmscua-overlay"
"$bin/cua" skydive --display DP-1 --gnome --overlay ink --interactive \
  --connect --exit "$alias_name" --macos-compat \
  'Point out the next step in this app. Wait for me to try it.'
```

The Shell draws plain labels, rectangles, arrows and ink in a click-through
layer. Its buttons request Pause, Resume and Stop. A successful drawing
receipt means Shell accepted the update. Repaint may happen later.

**KMS captures visible annotations.** With `--overlay ink`, guidance and
controls can be sent back to the service. Use `--overlay controls` to omit
the canvas and black out the top 12% of the video, including any app content
in that strip. Both modes reserve the strip against model pointer gestures.
Omit the overlay to use terminal labels and optional `--notify` on exit.
Ask for a **text label** when you want a written answer. The terminal
prints consecutive identical labels once. A clear resets that state and
leaves terminal history intact. The Shell still receives each drawing.

## Input and takeover

**`--execute` permits automatic desktop input without a prompt per action.**
Use it only on a dedicated session with trusted apps. Instructions inside
screen content can mislead a model. A model with keyboard and mouse access
can launch programs, send messages and change files. Run the controller in
a separate terminal outside the shared display, preferably over SSH. Use
`--max-actions` to set an attempt budget for the whole session (default 40).
The session becomes view-only when the budget runs out.

```sh
"$bin/cua" skydive --display DP-1 --gnome --interactive --execute \
  --connect --exit "$alias_name" --macos-compat --max-actions 5 \
  'Open Activities with Super and search for Calculator. Stop there.'
```

* A physical session requires an updated `cuad` with a working seat0
  [activity monitor](../crates/cuad/src/server/activity.rs). Mouse, touch
  or key activity, hotplug, monitor loss or queue overflow pauses control.
  Device events stay inside the daemon. Other programs using an exclusive
  evdev grab can hide activity. Keep a separate stop channel available.
* Release keys and buttons, then use `:resume` with a new instruction.
  Local input invalidates pending work, including delayed acknowledgements.
  The helper checks the exact instruction event ID. The service can still
  send a late command after acknowledging a newer instruction. The wire
  protocol cannot prove which frame a command used.
* Each attempt requires a new capture less than one second old. The
  [Rust executor](../crates/cua/src/live/skydive/gesture.rs) checks session,
  layout and bounds. Application typing needs stable AT-SPI focus. GNOME
  search uses the Shell overview state over D-Bus. Launcher shortcuts map
  to Super. Text uses direct keys without clipboard fallback. Some mouse
  actions such as middle click can still paste an app selection.
* A positive reply means the local backend submitted the gesture. Focus
  can change during dispatch. Check the next screen to verify the outcome.
  Pause cannot undo completed input or recall a private gesture already
  handed to the compositor.

## Run a task off the physical seat

Start the [private GTK demo](private-desktop.md) in a separate terminal,
then set `session` to its directory. It has its own Sway compositor,
virtual pointer, keyboard, temporary home and bus. No host `cuad`, GNOME
extension or raw desktop capture permission is required.

```sh
"$bin/cua" skydive --private "$session" --interactive --execute \
  --connect --exit "$alias_name" --macos-compat --max-actions 4 \
  'Type Hello Wayland in the notes field, press Enter and read the new title.'
```

The controller checks the focused window around capture and the backend
checks its ID again before input. When a move is followed immediately by a
click without coordinates, the private backend can take an extra local
frame before the next video tick. The same window must still have focus
and the move must be less than one second old. If a capture sees a
different window or unstable focus, the backend forgets the previous
pointer position. A new move or explicit coordinates are then required
for pointer input. Each dispatched gesture uses the session budget.

Host activity does not pause the private seat. Use stdin to stop it.
By default the app shares your account's files and network
access. The launcher omits proxy environment variables. Use an independently
network-restricted environment before running a browser. Sway does not
provide [Waywire delivery receipts](https://github.com/joshuadavidthomas/waywire/blob/main/docs/input-delivery.md).

## What has been tested

The integrated controller [passed two hosted runs](live-session.md#hosted-scanout-lab)
on isolated Sway desktops. Skydive matched a landscape, waited for the
app to change, selected the correct decoded image and typed its row stride.
It read back both freshly generated run IDs and calculated the padding
per frame. [Scanout Lab](private-desktop.md#scanout-lab) includes an offline
check and instructions for repeating the hosted test.

The [earlier hosted experiment](live-session.md#gnome-browser-experiment)
used a temporary task-limited adapter on GNOME Wayland. Skydive launched
Firefox, searched YouTube and correctly identified a title and channel.
The browser used a signed-out profile and started on YouTube.

The integrated version has separate checks for relayed exit STUN, local
Rust and Pion WebRTC, interactive corrections, private GTK actions,
headless GNOME Shell drawing and controls, and arming the real activity
watch. Real primary-output capture was also exercised with both local
simulators, including a rejected click and an interactive pause and resume.
The hosted runs on Sway did not exercise physical input takeover or the
GNOME overlay. Those paths have separate local checks.

## Linux demos worth trying

| Request | What would make the demo convincing |
|---|---|
| “Teach me how to route a microphone in qpwgraph.” | Point to the two ports, let the person connect them, then recognize the new link. No speech or mic capture is needed. |
| “Watch this build and catch the first error even if it scrolls away.” | Retain a short burst around visual changes in the [frame history](../crates/cua/src/live/feed/timeline.rs). Show the actual error frame and discard it when the task ends. |
| “Check my GTK app at 100% and 150% scaling.” | Run a repeatable interaction in a private session, show clipped controls side by side and attach the frame where the layout broke. |
| “Find a reference video while I keep coding.” | Search in a separate browser session and return the title and link without moving the host pointer or taking keyboard focus. |
| “Watch me do this once, then draft a shortcut.” | Capture an explicitly recorded demonstration, propose a readable sequence of typed actions and replay it only after review against a disposable fixture. |

These are proposed acceptance tests. The hosted browser experiment
verified only the foreground search on one display.
