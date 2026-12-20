# Skydive on Linux

Use one session to ask “Show me where to click”, try the step yourself,
then ask “Did that work?” The controller keeps sending video while you
type follow-ups. It can show guidance on GNOME, drive a dedicated test
desktop, or handle a GUI task in the background on a private compositor.
The model runs remotely. Audio devices are never opened.

## Idle-standby resident daemon (`cua skydive serve`)

For low-latency follow-up prompts without paying a WebRTC cold-start each
turn — or for wiring GNOME keyboard shortcuts, launchers, or a future
voice-to-text / PipeWire push-to-talk daemon — run the resident idle-standby
daemon:

```sh
# Starts in 0-FPS standby (no capture, no network sockets)
cua skydive serve --display DP-1 --idle-ttl 180 --fps 12 \
  --connect --netns-tun tun0 --macos-compat --gnome --execute

# From another shell, hotkey, or voice-to-text hook:
cua skydive send 'Open Settings and switch to Dark mode'
cua skydive send 'Scroll down to Appearance'     # injects into the warm session (0 cold-start)
cua skydive pause                                 # immediately suspends frames & input
cua skydive resume 'Close the Settings window'    # resumes with a new prompt
cua skydive status --json                         # state, idle_secs, session_secs, counters
cua skydive stop                                  # stops WebRTC, returns to 0-FPS standby
cua skydive shutdown                              # stops session and exits cleanly
```

* **Socket & permissions**: defaults to `$XDG_RUNTIME_DIR/kmscua/skydive.sock`
  (fallback `/tmp/kmscua-<uid>/skydive.sock`), overridable via `--socket` or
  `KMSCUA_SKYDIVE_SOCK`. The parent directory is `0700` and the socket is
  `0600`. Stale sockets (`ECONNREFUSED`) are recovered automatically; a live
  listener fails loudly.
* **Idle TTL & unlimited sessions**: `serve` runs `cua-skydive --seconds 0`
  (no arbitrary wall-clock cap) with unlimited actions by default (optional
  `--max-actions N`). After `--idle-ttl` seconds without prompts, gestures, or
  annotations (default `180 s`, `0` disables), the daemon stops the child
  session and drops back to 0-FPS `standby`.
* **JSONL UDS protocol**: each connection sends one newline-terminated JSON
  object (≤ 32 KiB, e.g. `{"op":"send","prompt":"..."}`, `{"op":"pause"}`,
  `{"op":"resume","prompt":...}`, `{"op":"stop"}`, `{"op":"status"}`,
  `{"op":"shutdown"}`) and receives one JSON line (`{"ok":true,...}` or
  `{"ok":false,"error":"..."}`), making external hotkey or voice-input hooks
  trivial to integrate.
* **Systemd user unit**: see [`packaging/kmscua-skydive.service`](../packaging/kmscua-skydive.service).

## Start locally (one-shot)

[Build or install the client and helper](../README.md#optional-skydive-webrtc-cua-skydive).
System installs place internal helpers (`cua-skydive`, `kmscua-overlay`) under
`/usr/local/libexec/kmscua/`; in-tree builds resolve them beside `cua` or via
`KMSCUA_LIBEXEC_DIR`.

These commands use a local simulator. It acknowledges instructions and
displays numbered labels. It has no model or ChatGPT sign-in.

```sh
cua skydive --synthetic --interactive 'Describe the square'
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
A service hangup, session closure, failed safety check, or unsupported
confirmation ends the session. The service may impose a shorter lifetime.

## Connect over direct Cage L3 TUN (recommended)

Inside a fail-closed Cage L3 egress namespace (`caisson` / `cage-l3d` v2 —
currently closed-source — on `ft-egress` or `egress`/`irv`), single-binary
native Rust `cua-skydive` (`webrtc 0.21` / `rtc 0.21`) routes STUN, WebRTC
UDP, and HTTPS signaling directly over `tun0` with zero inner `mihomo` and
zero `tun2socks`:

```sh
# Offline STUN + offer check inside ft-egress (no ChatGPT sign-in)
sudo ip netns exec ft-egress /usr/bin/setpriv \
  --reuid="$(id -u)" --regid="$(id -g)" --clear-groups --no-new-privs \
  /usr/bin/env -i HOME="$HOME" PATH=/usr/local/bin:/usr/bin:/bin \
  KMSCUA_SKYDIVE_STUN=74.125.250.129:19302 \
  sh skydive/check-tunnel.sh

# Hosted setup-only check directly over tun0 with native Rust WebRTC (stops at session.created; no media)
sudo ip netns exec ft-egress /usr/bin/setpriv \
  --reuid="$(id -u)" --regid="$(id -g)" --clear-groups --no-new-privs \
  /usr/bin/env -i HOME="$HOME" PATH=/usr/local/bin:/usr/bin:/bin \
  KMSCUA_SKYDIVE_STUN=74.125.250.129:19302 \
  /usr/local/libexec/kmscua/cua-skydive --netns-tun tun0 --macos-compat \
  --connect --check-connection
```

`--netns-tun <IFACE>` (or `KMSCUA_SKYDIVE_TUN`) fails closed before sending a
packet: it validates interface name syntax, sysfs TUN type (`65534`), exclusive
single `default dev <IFACE>` IPv4 route, binds UDP strictly to `<iface_ip>:0`,
and verifies `ip -4 route get` per candidate stays on `<IFACE>`.

When not inside a Cage L3 namespace, `cua-skydive` also supports a local mixed
HTTP CONNECT + SOCKS5 UDP ASSOCIATE proxy via `KMSCUA_SKYDIVE_PROXY=127.0.0.1:PORT`
(`cua-skydive --check-proxy`).

**All examples below with `--connect` use the Codex ChatGPT sign-in, share
video, and may consume account usage.** The unofficial service
[rejected Linux](field-notes-skydive.md#isolating-the-platform-rejection-2026-12-19)
during testing. `--macos-compat` explicitly declares `macos` on the wire;
`--gnome` describes the actual Linux environment separately in the session
context. The private backend supplies its own Sway context.

## Live GNOME guidance

Install the [Shell 51 extension](gnome-overlay.md) as the desktop user
(`kmscua-overlay` is installed under `/usr/local/libexec/kmscua/`). Select the
primary connector from `cua displays` and verify the stream grant and seat
checks in [the README](../README.md#autonomous-live-runner-cua-live).

```sh
cua skydive --display DP-1 --gnome --overlay ink --interactive \
  --connect --netns-tun tun0 --macos-compat \
  'Point out the next step in this app. Wait for me to try it.'
```

The Shell draws plain labels, rectangles, arrows, and ink in a click-through
layer. Its buttons request Pause, Resume, and Stop. A successful drawing
receipt means Shell accepted the update; repaint may happen later.

**KMS captures visible annotations.** With `--overlay ink`, guidance and
controls can be sent back to the service. Use `--overlay controls` to omit
the canvas and black out the top 12% of the video, including any app content
in that strip. Both modes reserve the strip against model pointer gestures.
Omit the overlay to use terminal labels and optional `--notify` on exit.
Ask for a **text label** when you want a written answer. The terminal prints
consecutive identical labels once; a `clear` resets that state without erasing
terminal history.

## Input and takeover

**`--execute` permits automatic desktop input without a prompt per action.**
Use it only on a dedicated session with trusted apps. Instructions inside
screen content can mislead a model. Run the controller in a separate terminal
outside the shared display, preferably over SSH. Actions are unlimited by
default; pass `--max-actions N` if you want an explicit per-session cap.

```sh
cua skydive --display DP-1 --gnome --interactive --execute \
  --connect --netns-tun tun0 --macos-compat --max-actions 5 \
  'Open Activities with Super and search for Calculator. Stop there.'
```

* A physical session requires an updated `cuad` with a working seat0
  [activity monitor](../crates/cuad/src/server/activity.rs). Mouse, touch,
  or key activity, hotplug, monitor loss, or queue overflow pauses control.
  Device events stay inside the daemon. Other programs using an exclusive
  evdev grab can hide activity; keep a separate stop channel available.
* Release keys and buttons, then use `:resume` with a new instruction. Local
  input invalidates pending work, including delayed acknowledgements.
* Each attempt requires a fresh capture less than one second old. The
  [Skydive executor](../crates/cua/src/live/skydive/gesture.rs) checks session,
  layout, and bounds; GNOME search checks Shell overview state over D-Bus and
  maps launcher shortcuts to Super.
* A positive reply means the local backend submitted the gesture. Check the
  next screen to verify the outcome.

## Run a task off the physical seat

Start the [private GTK demo](private-desktop.md) in a separate terminal,
then pass `--private "$session"` (or set `KMSCUA_PRIVATE`). It has its own
Sway compositor, virtual pointer, keyboard, temporary home, and bus — no host
`cuad`, GNOME extension, or raw desktop capture permission is required.

```sh
cua skydive --private "$session" --interactive --execute \
  --connect --netns-tun tun0 --macos-compat --max-actions 4 \
  'Type Hello Wayland in the notes field, press Enter and read the new title.'
```

The Skydive private wrapper checks the focused window around capture and guards
each command with that Sway container ID (`guard ID`). When a move is followed
immediately by a positionless click, it takes an extra local frame requiring
the same focused window within one second. Host activity does not pause the
private seat; use stdin (`:stop`) to stop it.

## What has been tested

* **Direct Cage L3 v2 TUN hosted setup checks (2026-12-20)**:
  single-binary native Rust `cua-skydive` (`webrtc 0.21` / `rtc 0.21`) passed
  **4/4** (`data channel open → Skydive connected → Session confirmed`, zero
  stream-0 stalls, zero unmatched datagrams) directly over `caisson` /
  `cage-l3d` v2 `tun0` on both `ft` (`4.65 s` & `4.45 s`, MTU 1492) and `irv`
  (`5.90 s` & `4.42 s`, MTU 1420)
  ([field notes](field-notes-skydive.md#testing-through-cage-openvpn-and-direct-tun-2026-12-19-to-2026-12-20)).
* **Hosted Scanout Lab (2026-12-20)**: two full runs on isolated Sway desktops
  matched orientations, identified intact row strides, typed answers, and read
  back run IDs ([field notes](field-notes-skydive.md#hosted-scanout-lab-2026-12-20)).
* **GNOME browser experiment (2026-12-19)**: launched Firefox and verified
  changing-screen visual interaction on Wayland ([field notes](field-notes-skydive.md#gnome-browser-experiment-2026-12-19)).
* Offline checks cover loopback Rust WebRTC, TUN fail-closed guards,
  interactive corrections, private GTK actions (`private-desktop/smoke`), and
  headless GNOME Shell overlay (`overlay/tests/headless.sh`).
