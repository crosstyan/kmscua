# Skydive Field Notes (2026-12-19 – 2026-12-20)

Historical test logs and empirical measurements collected while bringing up the
optional `cua skydive` WebRTC transport, an earlier Go Pion peer and SSH exit
(both since removed from the codebase after native Rust WebRTC succeeded
directly over Cage L3 `tun0`), and the Cage L3 namespace path. For the current
architecture and protocol reference, see [docs/live-session.md](live-session.md)
and [docs/skydive-linux.md](skydive-linux.md).

## Initial loopback & mixed-proxy checks (2026-12-19)

Run `cargo test --locked --manifest-path skydive/Cargo.toml`. A codec test
round-trips H.264 through a decoder. A separate process test verifies a real
loopback WebRTC connection, distinct RTP timestamps, the typed prompt event,
zero audio writes, and a failed result for a scripted click. The simulator
does no inference.

On 2026-12-19, a Linux offer without an audio section returned HTTP 400. Adding
an empty audio track produced a WebRTC answer, then the peer disconnected. The
original helper used the HTTP proxy for signaling and direct UDP for ICE.
Independent STUN probes observed different public addresses on those paths.
With the mixed listener, STUN by hostname failed at proxy DNS resolution; a
numeric STUN destination worked.

Two further setup checks pinned HTTPS and UDP to the same fixed-exit Mihomo
listener. A socket trace of the helper showed only loopback destinations in
both checks. This checks the helper's behavior; the upstream route and visible
exit address depend on the proxy configuration.

| Check | UDP datagrams sent / received | Last observed stage |
|---|---|---|
| First | 21 / 20 | Data channel open, timed out waiting for `session.created` |
| Second | 21 / 15 | ICE disconnected before data channel open |

Neither check sent a prompt, video, or microphone audio. The first result
confirms a working data channel is possible. UDP replies alone do not establish
that authenticated ICE checks are succeeding. The client uses a one-second ICE
keepalive and a ten-second disconnect timeout to tolerate delayed replies.

The pinned
[opendyv troubleshooting notes](https://github.com/OttoOps/opendyv/blob/d20e6a4aa65302c9d6b273ebf916fc92052f1f37/docs/src/troubleshooting.md#live-session-rejected-before-sessioncreated)
report separate platform and audio negotiation restrictions. The helper
declares the actual OS by default; a successful signaling response alone does
not establish platform support.

## Testing through Cage OpenVPN and direct TUN (2026-12-19 to 2026-12-20)

On 2026-12-19, `skydive/check-tunnel.sh` ran inside a Cage OpenVPN network
namespace (`ft-egress`) via a temporary loopback Mihomo listener bound to
`tun0`. STUN confirmed the same pinned public exit on both paths. The three
setup checks below received an HTTPS answer, reached ICE Connected, and stalled
during DTLS. Socket tracing saw only loopback addresses in the helper. Counts
classify each UDP datagram by its first record. No check received a datagram
starting with DTLS application data; the relay dropped zero unmatched replies.

| Path to the same exit | STUN sent / received | DTLS control sent / received | Result |
|---|---|---|---|
| Rust via fixed mixed listener | 25 / 16 | 10 / 6 | Channel closed during setup |
| Rust via OpenVPN over that listener | 28 / 16 | 2 / 4 | Channel open timed out |
| Pion via the same OpenVPN tunnel | 45 / 17 | 9 / 6 | DTLS never connected, ICE later disconnected |

The earlier Pion transport (removed from current code) started an adjacent Go
binary with a cleared environment and private pipes. It used a single loopback
UDP socket, no external ICE servers, an empty Opus track, and a negotiated data
channel on ID 0. The cross-language loopback check passed. The hosted failure
also occurred with this independent WebRTC stack, so the result did not isolate
a bug in the Rust implementation.

[Freefall's protocol notes](https://github.com/colonelpanic8/freefall/blob/9480a079783b88e1848c282bd1639d90db494374/docs/protocol.md#media-and-command-channel)
describe a race on stream 0 in `webrtc-rs 0.17.4` when a server message reaches
SCTP before the local channel opens. The Pion check did not complete DTLS, so
that race did not account for that run.

The [latency tests](../skydive/src/relay/latency.rs) establish a WebRTC data
channel between two local peers at 440 ms simulated round-trip time. Both full
ICE and ICE Lite also passed a separate datagram-echo experiment on the private
tunnel and received a scripted `session.created`.

**2026-12-20 update (direct Cage L3 v2 TUN & hosted WebRTC HIL):** `cua-skydive`
added fail-closed `--netns-tun <IFACE>` (env `KMSCUA_SKYDIVE_TUN`), validating
sysfs TUN type (`65534`), exclusive `default dev <IFACE>` IPv4 route, and
per-candidate route pinning without needing a temporary inner Mihomo proxy.
Running unprivileged via `setpriv` inside `caisson` / `cage-l3d` v2 (currently
closed-source) egress namespaces (`ft-egress` and `egress`/`irv`), with zero
remote `--exit` SSH relay, zero inner Mihomo, and zero `tun2socks`:

| Instance / namespace | `tun0` MTU | Stack & command | Result | Time | Datagrams sent / recv | Unmatched |
|---|---:|---|---|---:|---|---:|
| `ft` (`ft-egress`) | 1492 | `skydive/check-tunnel.sh` | STUN + clean `srflx` offer | — | — | 0 |
| `ft` (`ft-egress`) | 1492 | Native Rust `cua-skydive` (no `--pion`), run 1 | `EXIT=0`, `Session confirmed` | 4.65 s | 17 / 22 | 0 |
| `ft` (`ft-egress`) | 1492 | Native Rust `cua-skydive` (no `--pion`), run 2 | `EXIT=0`, `Session confirmed` | 4.45 s | 19 / 26 | 0 |
| `irv` (`egress`) | 1420 | Native Rust `cua-skydive` (no `--pion`), run 1 | `EXIT=0`, `Session confirmed` | 5.90 s | 22 / 27 | 0 |
| `irv` (`egress`) | 1420 | Native Rust `cua-skydive` (no `--pion`), run 2 | `EXIT=0`, `Session confirmed` | 4.42 s | 18 / 24 | 0 |
| `ft` (`ft-egress`) | 1492 | Legacy Go Pion (`--pion`) | `EXIT=0`, `session.created` | 4.36 s | 23 / 24 (last ICE RTT 366 ms) | 0 |
| `irv` (`egress`) | 1420 | Legacy Go Pion (`--pion`) | `EXIT=0`, `session.created` | 4.73 s | 25 / 25 | 0 |

Native single-binary Rust `cua-skydive` (`webrtc 0.21` / `rtc 0.21`, without
Pion) passed **4/4** (`data channel open → Skydive connected → Session
confirmed`, setup-only, no media or prompt, zero stream-0 stalls, zero
unmatched datagrams) directly over `tun0`. Following this verification, both
the Go Pion peer and the remote SSH exit helpers were removed from the
codebase.

## Isolating the platform rejection (2026-12-19)

On 2026-12-19 a temporary Pion peer ran on the same pinned exit, reached over
relayed SSH. Only the exit handled WebRTC UDP. The workstation checked the STUN
mapping against the exit pin, kept ChatGPT credentials local, and sent the
Linux offer through the same HTTPS proxy as before. The local socket trace
recorded only loopback destinations. The peer had no prompt, media samples, or
input path and was removed after the check.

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

A second setup check ran Pion on the same pinned exit with `--macos-compat`.
This changes only `session.computer.platform` to `macos` in the offer; the HTTP
user agent still identified Linux. ICE and DTLS connected, the data channel
opened, and the `session.created` ID matched the HTTPS answer. The last
measured ICE round trip was 17 ms. The check stopped without sending a prompt,
screen frames, or microphone audio. An offline regression test sends that error
immediately on channel open, closes the server after 200 ms, and verifies that
the Rust client reports the rejection without echoing private details at 440 ms
simulated round-trip time.

## GNOME browser experiment (2026-12-19)

On 2026-12-19 a temporary peer on the pinned exit received compressed video and
typed events over relayed SSH. ChatGPT credentials and signaling stayed on the
workstation. A 15-second, 90-frame view-only test identified the wallpaper as a
cluster of multicolored spheres and returned a structured `computer.label`
command over the data channel.

A separate test adapter checked the active seat, layout, and visible
application before submitting desktop input through `cuad`. A temporary GNOME
launcher opened a fresh Firefox profile in a loopback-only network namespace
with a proxy bridge. With `--gnome` supplying `session.context`, the adapter
mapped the symbolic launcher shortcut to Super. Skydive launched Firefox,
searched YouTube from the home page, and correctly reported a video title and
channel without operator input (350 frames in 78 seconds). Both temporary test
components were removed; the production [controller and exit](skydive-linux.md)
were built separately.

## Hosted Scanout Lab (2026-12-20)

On 2026-12-20 (Singapore time) the integrated `cua skydive` controller
completed two [Scanout Lab](private-desktop.md#scanout-lab) sessions against
the hosted service. Each used an isolated 1280 × 720 Sway desktop, H.264 at up
to 8 fps, typed prompts, and terminal feedback. The service received `macos` in
the platform field and Linux/Sway in the session context. The guest had no
external network or host home. The workstation used loopback proxies for
signaling and relayed SSH to the pinned Pion exit; socket tracing saw only
loopback IP destinations locally.

The prompt contained no answers. The app shuffled three orientations of an
asymmetric landscape, and after a correct click and three-second delay chose a
random row stride, copying a 320 × 180 XRGB8888 image into a padded buffer and
decoding it with three candidate strides. The model had to type the intact
stride and read back a verification code generated only after pixel-exact
validation.

| Run | Output | Strides on screen (B) | Entered (B) | Padding per row (B) | Padding per frame (B) | Run ID read back |
|---|---|---|---:|---:|---:|---|
| 1 | A | 1600, 1312, 1376 | 1600 | 320 | 57,600 | BIRCH211 |
| 2 | B | 1504, 1440, 1376 | 1504 | 224 | 40,320 | ORBIT136 |

Both first submissions were correct in each run, and the service calculated
both padding totals on follow-up. Run 1 exposed two positionless clicks after a
move had consumed the current frame and duplicate terminal labels; after those
fixes, run 2 dispatched all eight gestures with zero refusals and acknowledged
all labels.
