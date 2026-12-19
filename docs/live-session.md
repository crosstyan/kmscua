# A live desktop agent for Linux

## Implemented

[Build and run the live planner](../README.md#live-planner). The first
implementation uses the physical seat and Dive Makeup's Classic planners.
It includes a [Rust controller](../crates/cua/src/live.rs), an optional
[DMA-BUF stream](../crates/stream/src/lib.rs) and a [Go worker](../worker/README.md).
The worker receives base64 JPEGs over JSON lines on private pipes. A request
ID binds each response to one image. The controller handles scaled crops,
display revisions, user approval, local focus checks and post-action observation.
Disconnecting a client cancels composite gestures in the daemon.

With [recent visual history](../README.md#recent-visual-history-with-gpt-63-astra)
enabled, the [sampler](../crates/cua/src/live/feed/timeline.rs) retains recent
frames during inference. The [worker](../worker/internal/classic/clip.go)
answers GPT-6.3 Astra’s client-side `video_read` calls against a frozen
window. It can return an observation request to continue watching. Each turn
can miss events that have already aged out by the next decision. A useful
next step is retaining significant transitions across longer model calls.

The [integration tests](../crates/cua/tests/live.rs) use a loopback server.
For a hardware smoke test on NVIDIA Wayland, a temporary daemon exported
a 2560×1440 primary scanout and the user process converted it into a JPEG for
a read-only OpenAI Responses request. No input was injected. In a separate
640×360 synthetic test, the center of an Apply button was (490, 260).
GPT-5.4 mini proposed (490, 260) and GPT-4.1 mini proposed (540, 180).
One test cannot establish grounding accuracy.

## Target architecture

Keep model inference on a hosted service. The Linux client captures and
encodes frames, checks proposals, and controls input. The priority is visual
reasoning across turns with typed instructions. Voice is deferred.

The following sections describe proposed work. The controller should keep
observing during inference and input. For example, the user can type “move
that plot to the second slide”, watch a preview and interrupt mid-drag.

## What runs where

```text
  Physical seat                 Private desktop
  cuad (KMS + uinput)           Waywire (Smithay + virtual seat)
           │                            │
           └─────────────┬──────────────┘
                         ▼
  Stop / activity ──► cua live (Rust, user session) ──► preview
                         │              ▲
       authorized JPEG,  │              │ proposal, clarification,
       goal, history     ▼              │ annotation or result
                      Go worker (Dive Makeup packages)
                         │
                         └──► hosted model API
```

* **cuad** owns the physical input devices and scanout reader. Keep model
  credentials, audio, inference and networking out of it. A local stop must
  still work during a long gesture, blocked capture or stalled model call.
* **cua live** owns desktop permissions, privacy filtering, the sent-frame
  history, coordinate mapping and approval of every gesture. Start in guide
  mode. Only a local user gesture can arm control or resume after takeover.
* **Go worker** owns provider state, prompts, grounding and model calls.
  Give it an inherited socket pair with a length-prefixed header and optional
  binary image. Sandbox it away from the desktop sockets, raw scanout handles
  and the legacy `cuad` socket. A separate process under the same UID alone
  offers no such isolation.

## Reusing Dive Makeup

The [planner source](../worker/NOTICE.md) is adapted from [Dive Makeup](https://github.com/web-casa/divemakeup/tree/4d127d3192392be14981fbaf9b3e759061f083c7).
Its Go packages are under `internal/`. The worker extracts the Classic provider
code and the endpoint helpers, with the upstream Apache-2.0 license and notices.
The Rust workspace can still build independently.

| Go package at `4d127d3` | Use |
|---|---|
| `internal/engine/classic/providers.go` | Call `Planner.Plan` with the goal, recent history and a filtered JPEG. Return one action, inspect request, clarification, refusal or completion. Reuse the OpenAI-compatible, Responses and Anthropic clients. |
| `internal/decision` and `internal/decision/grounding` | Reuse model routing, point resolution and zoom transforms. Resolve each crop against the original observation exactly once. |
| `internal/engine/realtime` and `internal/adapters/realtime` | Reuse connection setup, provider capabilities, turn cancellation, audio and annotation events. The shared interface takes a turn with an optional image. Continuous desktop capture still needs its own producer. |
| `internal/engine/tutor` | Reuse guidance and interruption behavior. An annotation is never permission to click. |

The full Classic engine and SafetyBroker assume window identity and integrity
checks. The broker expects a window ID, PID and process start time. KMS alone
cannot supply these. Use the lower-level planner first, with the Rust controller
enforcing explicit display consent, frame freshness, stop handling and target
checks. Leave unsupported operations disabled. Never synthesize a window ID
or report that an unknown target passed verification. In particular, pause
before typing if the destination cannot be established.

On Linux with Go 1.27.5 and CGO off, `go list -deps` found only the standard
library and internal packages for Classic. Adding the realtime adapters brought
in `github.com/coder/websocket` without MyGo or SQLite. The following offline
tests passed in the original checkout. They do not exercise the proposed bridge.

```sh
GOTOOLCHAIN=local CGO_ENABLED=0 go test -mod=readonly -skip 'LiveSmoke|TestLive' \
  ./internal/engine/classic ./internal/engine/realtime \
  ./internal/adapters/realtime/openai ./internal/adapters/realtime/gemini
```

## Physical desktop — use the existing KMS path

Start with one explicitly selected monitor and the existing JPEG screenshot
request. This works below Wayland and gives the planner exactly the image
format it expects. Use compositor or AT-SPI information as additional evidence
when available. On a shared seat, suspend model observation and control on
lock, greeter, session switch or loss of the session-state signal. A KMS frame
can include everything visible on that output, including agent overlays. Use
a separate preview or suppress affected frames until a clean image is available.

For continuous observation, adapt the following ideas from RustDesk at
`e52d5a3`. Use the existing MIT libdrmtap implementation. RustDesk's
[root license](https://github.com/rustdesk/rustdesk/blob/master/LICENCE) is AGPLv3.

| RustDesk design | Application to kmscua |
|---|---|
| [DRM reader](https://github.com/rustdesk/rustdesk/blob/e52d5a3c74c51fd0bd2862835576f529fb366940/libs/scrap/src/common/drm_reader.rs) and [unprivileged conversion](https://github.com/rustdesk/rustdesk/blob/e52d5a3c74c51fd0bd2862835576f529fb366940/libs/scrap/src/common/drm_render.rs) | Pass the DMA-BUF via SCM_RIGHTS with plane layout, modifier, screen identity and **exporting GPU's render node** to a trusted local converter. Use that GPU for frame conversion. Keep a CPU fallback. |
| [Stream pacing](https://github.com/rustdesk/rustdesk/blob/e52d5a3c74c51fd0bd2862835576f529fb366940/src/ipc/drm.rs#L1042-L1186) | Limit frames in flight, replace unsent frames with the latest, and let the consumer request a rate. Keep cursor and topology events separate. Invalidate outstanding proposals on a layout change. |
| [Cursor calibration](https://github.com/rustdesk/rustdesk/blob/e52d5a3c74c51fd0bd2862835576f529fb366940/src/server/drm_capturer.rs#L1293-L1368) | For an unknown hotspot, compare settled cursor-plane positions with two independent recent absolute injections under the same mapping. Accept only agreeing estimates. Preserve known hardware values. |
| [Wayland keyboard map](https://github.com/rustdesk/rustdesk/blob/e52d5a3c74c51fd0bd2862835576f529fb366940/src/server/uinput/layout/wayland.rs) | Read the session's keyboard map in the user process. Keep uinput for injection. Test the active layout group separately. |

The vendored [FFI](../third_party/libdrmtap/bindings/rust/libdrmtap-sys/src/lib.rs)
already declares `drmtap_grab_desc`, `drmtap_render_node`, `drmtap_open_render`
and `drmtap_convert_dmabuf`. See the [Rust wrappers](../crates/libdrmtap/src/split.rs).
Follow the [ownership rules](../third_party/libdrmtap/include/drmtap.h). Send a
real FD with each export because framebuffer IDs can be recycled. Convert and
close on one thread. Materialize a stable model image before reusing the
conversion buffer. An open scanout FD is not an immutable observation.

Use a dedicated, explicitly authorized physical-seat monitor that emits only
activity and health signals. Exclude the agent's own uinput devices. Stop on
monitor loss. A [global shortcut](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html)
provides an independent stop. A GNOME Shell filter can miss events
[handled by Mutter](https://github.com/GNOME/mutter/blob/51.2/src/core/events.c)
before [later filters run](https://github.com/GNOME/mutter/blob/51.2/clutter/clutter/clutter-event.c).

## Private desktop — try Waywire before writing a compositor

[Waywire](https://github.com/joshuadavidthomas/waywire) owns the scene and
seat for applications launched inside its session. Its compositor can tell
whether a dialog took a click that was meant for another window. KMS can
only show the resulting pixels. A private desktop still needs separate file,
credential and session-bus isolation.

1. Launch the Rust desktop adapter inside Waywire's private session. Use
   [ScreenCast and RemoteDesktop together](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html)
   for PipeWire and libei. Require an actual frame and a verified coordinate
   mapping before enabling input.
2. Subscribe to [InputDelivery1](https://github.com/joshuadavidthomas/waywire/blob/main/docs/input-delivery.md)
   from the process opening the input session. Check the version and correlate
   receipts by source and serial. Stop on dropped input or an unexpected window.
   Use v3 `WaitSettled` followed by a fresh frame to check the result.
3. Keep the agent local to that desktop. The [remote agent interface](https://github.com/joshuadavidthomas/waywire/blob/main/docs/backends-and-remote-agents.md)
   is a design sketch. A human can watch from a viewer while the local agent
   receives frames independently. Test takeover during a drag.

That same adapter could later support a portal-only GNOME session without
Waywire receipts. This host advertises RemoteDesktop v2, ScreenCast v5 and
GlobalShortcuts v2. Interactive grants and input mapping remain untested.

## One test that distinguishes the two desktops

Open a settings window and arrange for a modal dialog to replace it between
planning and input. Issue the same click followed by typing on both backends.

| Question | KMS on the host | Waywire in a private session |
|---|---|---|
| Did the executor submit the click? | uinput submission result | libei submission result |
| Where did it land? | Unknown from KMS alone | The compositor receipt identifies the delivery target or reports a drop |
| Did the intended setting change? | Check new pixels or AT-SPI | Check new pixels or app state after delivery |

Both paths must withhold the text when the intended destination is uncertain.
The new information from Waywire is the middle row. Make delivery evidence
optional in the shared protocol. If a human is also connected via RustDesk,
treat that person's remote input as a takeover source. Test this explicitly
because a monitor limited to physical devices would miss another virtual mouse.

## The loop

Create a Rust `cua-session` library and a `cua live` entry point. Open one
desktop session, with capture and input bound to the same seat and grant.
Use a latest-value channel for frames, an ordered channel for control events
and an independent cancellation signal. Keep frame buffers out of JSON.

| Direction | Message | Meaning |
|---|---|---|
| Desktop → controller | `Frame(seq, captured_at, layout_rev, surface, damage?)` | Fresh buffer with a bounded lifetime. A repeated recording frame cannot advance the sequence. |
| Desktop → controller | `FocusChanged(target)`, `LayoutChanged(rev)`, `Revoked(reason)` | Invalidate incompatible plans immediately. Advertise which signals exist when opening the session. |
| Controller → worker | `Observe(id, instruction_rev, image, tiles)` | The controller stores the mapping from this ID to its local state. A provider adapter binds responses to the ID. |
| Worker → controller | `Propose(id, actions, expected_effect)` or `Annotate(id, shapes)` | Only the controller resolves coordinates and checks permissions. |
| Controller → executor | `Execute(epoch, command_id, gesture, deadline)` | Recheck cancellation on the input thread before injection and between gesture segments. |
| Executor → controller | `Submitted(command_id)`, `Delivered(command_id, target)`, `Rejected(reason)` | Report delivery only when the desktop can identify the actual recipient. |

Maintain a bounded latest-frame slot per output. A slow consumer skips obsolete
frames. Keep a short history of **metadata for frames actually sent**, including
session epoch, frame ID, monotonic capture time, layout revision, target identity
when available, and reversible per-tile transforms. Keep raw pixels local and
short-lived. For multiple monitors, render one active monitor at reading size
and optional thumbnails. Selecting a thumbnail requests a fresh view before
any click. Never reinterpret old coordinates against the latest layout.

1. A new typed instruction invalidates any outstanding plan. Pause pending
   input and wait for the controller to arm the new instruction.
2. Bind each proposal to its observation in the controller. Before each
   gesture, check epoch, layout, target, frame age, relevant pixels and
   authorization. Reject duplicates. On a mismatch discard the remaining plan
   and observe again. Require local confirmation for consequential operations.
3. Execute one short gesture or a bounded group with known preconditions.
   Observe continuously. A focus-changing click creates a checkpoint before
   typing. If the destination cannot be established, pause for confirmation.
4. Compare against the **pre-action** frame, using changes in the relevant
   region, optional focus evidence and an action-specific expected result.
   Distinguish input submitted, change observed and outcome verified. A quiet
   screen proves none of these. On uncertain completion, ask or replan without
   replaying a potentially completed action.
5. On interruption, increment the epoch, invalidate pending calls, interrupt
   holds and drags, and release only keys and buttons owned by the session.
   Keep failed releases tracked and block new input until reconciled. Late
   model responses cannot re-arm control.

## Direct Skydive sessions

[Build and run a session](../README.md#direct-skydive-sessions).
The [Rust helper](../skydive/src/main.rs) uses the peer, protocol and
authentication crates from [opendyv](https://github.com/OttoOps/opendyv/tree/d20e6a4aa65302c9d6b273ebf916fc92052f1f37).
The helper has its own Cargo workspace so ordinary builds skip WebRTC
and OpenH264. The Go planner remains independent.

1. The [controller](../crates/cua/src/live/skydive.rs) selects a primary
   scanout, a [private compositor](private-desktop.md) or synthetic video.
   It starts the adjacent `cua-skydive` as the same user without a sandbox.
   A u32 length precedes the initial UTF-8 instruction. In [managed mode](../skydive/src/controller.rs)
   the helper requests a frame with `F`. The controller replies with `P`
   to suspend video, or `V` plus a u64 generation and fixed-size RGBA.
   A `T` reply includes a u32-length follow-up before the pixels. `A`
   (gesture) and `D` (drawing) carry a generation and u32-length JSON up
   to 64 KiB. The controller replies with a single success byte (0 or 1).
   The optional final `L` carries a u32-length label up to 4096 bytes.
   Integers are little-endian. The controller escapes notification markup.
2. The optional [SSH exit](skydive-exit.md) terminates WebRTC on a trusted
   server. Signaling and authentication stay local. With local peers,
   WebRTC binds to loopback. With `--connect` and no exit, the
   [relay](../skydive/src/relay.rs) opens a local SOCKS5 UDP association
   and obtains a public mapping from STUN. The helper replaces host
   candidates with that mapping, rejects unexpected addresses and sends
   the offer to `https://chatgpt.com/realtime/sd` over the same listener
   using HTTPS CONNECT and Codex's file-backed ChatGPT sign-in. Redirects
   are disabled. Each accepted UDP/IPv4 answer candidate gets a connected
   loopback socket. The relay carries the opaque WebRTC datagrams over the
   same SOCKS association. One bundled transport is supported. Audio is
   negotiated with an empty track. The client discards incoming audio.
3. The helper checks the ID in `session.created` against the signaling
   answer before requesting video. For physical capture, the controller checks
   the local unlocked seat before and after each frame and validates the
   scanout region and layout revision. It downscales to fit H.264 Baseline
   Level 3.1. The helper encodes on the CPU and sends the prompt after the
   first video frame. No model runs locally.
4. The [event handler](../skydive/src/events.rs) rejects cancelled and
   repeated IDs, blocks input during pending safety checks, and stops on
   failed checks or tool requests. Gesture results report dispatch by the
   local controller. Text labels can be acknowledged on the terminal.
   Geometry needs the Shell bridge to accept the drawing.
   A prompt acknowledgement must match the submitted event ID to arm
   gestures. See [input and takeover](skydive-linux.md#input-and-takeover)
   for the local limits and what a receipt proves.

### Test results

Run `cargo test --locked --manifest-path skydive/Cargo.toml`. A codec test
round-trips H.264 through a decoder. A separate process test verifies a real
loopback WebRTC connection, distinct RTP timestamps, the typed prompt event,
zero audio writes and a failed result for a scripted click. The simulator
does no inference.

On 2026-12-19, a Linux offer without an audio section returned HTTP
400. Adding an empty audio track produced a WebRTC answer, then the peer
disconnected. The original helper used the HTTP proxy for signaling and
direct UDP for ICE. Independent STUN probes observed different public
addresses on those paths. With the mixed listener, STUN by hostname
failed at proxy DNS resolution. A numeric STUN destination worked.

Two further setup checks pinned HTTPS and UDP to the same fixed-exit
Mihomo listener. A socket trace of the helper showed only loopback
destinations in both checks. This checks the helper's behavior. The
upstream route and visible exit address depend on the proxy configuration.

| Check | UDP datagrams sent / received | Last observed stage |
|---|---|---|
| First | 21 / 20 | Data channel open, timed out waiting for `session.created` |
| Second | 21 / 15 | ICE disconnected before data channel open |

Neither check sent a prompt, video or microphone audio. The first result
confirms a working data channel is possible. UDP replies alone do not
establish that authenticated ICE checks are succeeding. The client now
uses a one-second ICE keepalive and a ten-second disconnect timeout to
tolerate delayed replies. The two subsequent checks below used those timings.

The pinned
[opendyv troubleshooting notes](https://github.com/OttoOps/opendyv/blob/d20e6a4aa65302c9d6b273ebf916fc92052f1f37/docs/src/troubleshooting.md#live-session-rejected-before-sessioncreated)
report separate platform and audio negotiation restrictions. The helper
declares the actual OS by default. A successful signaling response alone does not
establish platform support.

### Testing through Cage OpenVPN

The optional [tunnel check](../skydive/check-tunnel.sh) runs inside a dedicated
Cage OpenVPN network namespace. It starts a temporary Mihomo listener on
loopback bound to `tun0` for outbound traffic and removes it on exit. The
outer Cage tunnel must already be up and its watchdog healthy. This example
assumes systemd, iproute2, setpriv, Mihomo and a namespace named `ft-egress`.
Run from the repository root with the release helper built.

```sh
systemctl is-active --quiet cage@ft.service &&
sudo cage status ft | grep -q '^state: ok' &&
sudo ip netns exec ft-egress /usr/bin/setpriv \
  --reuid="$(id -u)" --regid="$(id -g)" --clear-groups --no-new-privs \
  /usr/bin/env -i HOME="$HOME" PATH=/usr/local/bin:/usr/bin:/bin \
  KMSCUA_SKYDIVE_STUN=74.125.250.129:19302 sh skydive/check-tunnel.sh
```

The default check contacts STUN and validates the offer locally. The numeric
STUN endpoint is an example that worked on the test date. Appending
`--connect` uses the Codex sign-in for a single Skydive setup check.
The helper stops before requesting frames or sending a prompt. For
[the optional Go peer](../README.md#optional-pion-peer) append
`--pion` for a proxy check or `--pion --connect` for a hosted setup check.

On 2026-12-19, STUN confirmed the same pinned public exit on both paths.
The three setup checks below received an HTTPS answer, reached ICE
Connected and stalled during DTLS. Socket tracing saw only loopback
addresses in the helper. Counts classify each UDP datagram by its first
record. No check received a datagram starting with DTLS application
data. The relay dropped zero unmatched replies.

| Path to the same exit | STUN sent / received | DTLS control sent / received | Result |
|---|---|---|---|
| Rust via fixed mixed listener | 25 / 16 | 10 / 6 | Channel closed during setup |
| Rust via OpenVPN over that listener | 28 / 16 | 2 / 4 | Channel open timed out |
| Pion via the same OpenVPN tunnel | 45 / 17 | 9 / 6 | DTLS never connected, ICE later disconnected |

The [Pion transport](../skydive/src/pion.rs) starts an adjacent Go binary with
a cleared environment and private pipes. It uses a single loopback UDP
socket, no external ICE servers, an empty Opus track and a negotiated
data channel on ID 0. The setup probe (`KSP1`) sends no media. The preview
(`KSP2`) waits for a matching session ID before sending a frame rate byte,
then `V` for H.264 samples or `T` for UTF-8 events, each followed by a
little-endian u32 length and payload. Rust retains the same credential,
signaling and proxy handling as the regular preview. The two peers exchange
length-prefixed SDP locally. Rust parses inbound events and verifies
`session.created`. The cross-language loopback check passed. The hosted
failure also occurred with this independent WebRTC stack, so the result
does not isolate a bug in the Rust implementation.

[Freefall's protocol notes](https://github.com/colonelpanic8/freefall/blob/9480a079783b88e1848c282bd1639d90db494374/docs/protocol.md#media-and-command-channel)
describe a race on stream 0 in webrtc-rs 0.17.4. It occurs when a server
message reaches SCTP before the local channel opens. The Pion check did
not complete DTLS, so that race cannot account for this particular run.

To include the cross-language test in the local suite, install the Go peer
beside Cargo's debug binary before running the tests.

```sh
mkdir -p skydive/target/debug
(cd skydive/pion && go test ./... && go build -mod=readonly -o ../target/debug/cua-pion .)
cargo test --locked --manifest-path skydive/Cargo.toml -- --include-ignored
```

The [latency tests](../skydive/src/relay/latency.rs) establish a WebRTC
data channel between two local peers at 440 ms simulated round-trip time.
Both full ICE and ICE Lite also passed a separate experiment that sent each
direction through a temporary datagram echo on the private tunnel. Those
tests received a scripted `session.created`. They establish that this tunnel
can carry WebRTC. They do not establish compatibility with Skydive's DTLS
peer or identify the exact reason its handshake stopped.

### Isolating the platform rejection

On 2026-12-19 a temporary Pion peer ran on the same pinned exit, reached
over relayed SSH. Only the exit handled WebRTC UDP. The workstation checked
the STUN mapping against the exit pin, kept ChatGPT credentials local and
sent the Linux offer through the same HTTPS proxy as before. The local
socket trace recorded only loopback destinations. The peer had no prompt,
media samples or input path and was removed after the check.

| Time from the first ICE request at the exit | Observation |
|---|---|
| 14 ms | First ICE response |
| 219 ms | First inbound DTLS control datagram |
| 263 ms | Pion reported DTLS connected |
| 298 ms | Data channel opened and inbound application data arrived |

The first service error matched the [platform rejection classifier](../skydive/src/signaling.rs).
No `session.created` arrived. This agrees with the
[opendyv report](https://github.com/OttoOps/opendyv/blob/d20e6a4aa65302c9d6b273ebf916fc92052f1f37/docs/src/troubleshooting.md#live-session-rejected-before-sessioncreated)
that the endpoint accepted macOS and Windows at the time of their test.

A second setup check ran Pion on the same pinned exit with
`--macos-compat`. This changes only `session.computer.platform` to
`macos` in the offer. The HTTP user agent still identified Linux.
ICE and DTLS connected, the data channel opened and the `session.created`
ID matched the HTTPS answer. The last measured ICE round trip was 17 ms.
The check stopped without sending a prompt, screen frames or microphone
audio. Both temporary peers were removed. Neither test exercised gestures
or visual inference. The compatibility flag requires `--connect`.

Moving the peer changed both the network path and the UDP socket setup.
This run leaves the cause of the earlier DTLS stalls open. It establishes
that even a working channel can end in a platform rejection. An offline
regression test sends that error immediately on channel open, closes the
server after 200 ms and verifies that the Rust client reports the rejection
without echoing private details at 440 ms simulated round-trip time.

### GNOME browser experiment

On 2026-12-19 a temporary peer on the pinned exit received compressed video
and typed events over relayed SSH. The exit could see that content. ChatGPT
credentials and signaling stayed on the workstation. A 15-second, 90-frame
view-only test identified the wallpaper as a cluster of multicolored spheres.
The service returned a structured `computer.label` command over the data
channel. The client renders that text locally.

A separate test adapter checked the active seat, layout and visible
application before submitting desktop input through `cuad`. A temporary
GNOME launcher opened a fresh Firefox profile in a loopback-only network
namespace with a proxy bridge. In the first run the operator supplied
Super after a rejected hotkey. In the second run, `--gnome` supplied
`session.context` and the typed prompt described GNOME. The adapter mapped
the symbolic launcher shortcut to Super. Skydive launched Firefox, searched
YouTube from the home page and correctly reported a video title and channel
without operator input. The run sent 350 frames in 78 seconds.

The temporary exit peer and input adapter were removed. The new
[controller and exit](skydive-linux.md) were developed separately.
The experiment established that the
service could act on changing desktop video. It did not test unrestricted
control, reliable cancellation or the local proxy's DTLS behavior.

### Hosted Scanout Lab

On 2026-12-20 (Singapore time) the integrated `cua skydive` controller
completed two [Scanout Lab](private-desktop.md#scanout-lab) sessions
against the hosted service. Each used an isolated 1280 × 720 Sway
desktop, H.264 at up to 8 fps, typed prompts and terminal feedback.
The service received `macos` in the platform field and Linux/Sway in
the session context. The guest had no external network or host home.
The workstation used loopback proxies for signaling and relayed SSH to
the pinned Pion exit. A socket trace of the local controller and children
in each run saw only loopback IP destinations. The exit handled WebRTC.

The prompt contained no answers. The app shuffled three orientations of
an asymmetric landscape. For the second run we chose a fresh board with
a different correct button before connecting. Only after a correct click
and a three-second delay did the app choose a random row stride. It
copied a 320 × 180 XRGB8888 image into a padded buffer, then decoded
that buffer with three candidate strides. The model had to type the
number below the intact image and read back a code generated only after
verification. No operator supplied gestures.

| Run | Output | Strides on screen (B) | Entered (B) | Padding per row (B) | Padding per frame (B) | Run ID read back |
|---|---|---|---:|---:|---:|---|
| 1 | A | 1600, 1312, 1376 | 1600 | 320 | 57,600 | BIRCH211 |
| 2 | B | 1504, 1440, 1376 | 1504 | 224 | 40,320 | ORBIT136 |

Both first submissions to the app were correct in each run. The app
compared all 57,600 decoded pixels with the original. A separate check
on the compositor PNG recordings found exactly one match to the reference
in each set of three images. The service correctly calculated both padding
totals on follow-up. In run 2 it also identified the sun on the right,
four reflection marks and a color strip running from white to near-black.
These are two observations on synthetic images, with no estimate of
general task accuracy or physical display calibration.

Run 1 exposed two early clicks without coordinates. The controller
refused them because a preceding move had already consumed the current
frame. The service retried. The controller also printed labels while
reporting failure to the service. After the fixes, run 2 dispatched all
eight gestures with no refusals and acknowledged the labels. The service
still repeated some text and sent `computer.clear`. Support for that
annotation command and suppression of duplicate terminal lines were
verified offline after run 2. These sessions used neither the physical
seat nor the GNOME extension.

## Remaining migration and visual demo

| Existing code | Proposed change |
|---|---|
| [Backend](../crates/cua/src/backend.rs) and [MCP](../crates/cua/src/mcp.rs) | Move observation, mapping and action execution into a session library. Preserve the current request/reply interface as a compatibility adapter. |
| [cuad worker](../crates/cuad/src/server.rs) and [recorder](../crates/cuad/src/recorder.rs) | Publish frames independently of recording. Move blocking encoding and file writes off the capture thread. Add a persistent session with a cancellable input worker. |
| [uinput](../crates/cuad/src/input.rs) and [XTEST](../crates/xcua/src/input.rs) | Extend xcua's held-input tracking and sliced waits to the whole session. Give the owning executor a disconnect watchdog. |
| [Virtual desktop](virtual-desktop.md) | Use [headless Sway](private-desktop.md) or vkms/Weston. Evaluate [Waywire](https://github.com/joshuadavidthomas/waywire) for a rootless Smithay desktop with [input receipts](https://github.com/joshuadavidthomas/waywire/blob/main/docs/input-delivery.md), clean overlays and human input arbitration. Only apps launched inside it are controllable. Isolate files, credentials and the session bus separately. |

**Next steps** — measure end-to-end interruption latency under load, retain significant visual transitions and evaluate Waywire delivery receipts against the GTK fixture.

**Cancellation test** — issue a drag in epoch 7, block the worker after the
button goes down, then trigger takeover. Assert that the executor emits a
release without waiting for the worker, discards the drag tail, and ignores
both a delayed reply and a duplicate command from epoch 7 after resumption.
Repeat with a release error and verify that the controller stays disarmed.

**First demo** — a local GTK fixture opens a dialog after a randomized delay.
The user types “open preferences, then select Dark”. The agent points, waits
for the real dialog and selects the option. Repeat with a stolen focus, a
monitor resize, a typed correction, a stalled model and an interrupted drag.
Use scripted proposals before plugging in inference. Require zero stale inputs
and zero stuck buttons. Report p50/p95 for prompt submission to first action, frame
age at dispatch, action to visible effect, and interruption to last injected event.
Track task completion separately from speed.

Two checks on `1252078` motivate the design. On an isolated 1920×1080 Xvfb,
all three clicks with a 900 ms delayed repaint returned the old image as
settled. A batch of mouse-down, invalid click, mouse-up skipped the release
and left button 1 pressed until explicitly released. Separately, a synthetic
60-frame 1080p30 GStreamer test passed through NVENC, H.264 parsing and RTP
packetization. It did not test desktop capture, network latency or inference.
