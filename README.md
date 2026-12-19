# kmscua

Computer use for Linux that works below the compositor.

`cuad` runs as root, reads the GPU scanout through
[libdrmtap](https://github.com/fxd0h/libdrmtap) (DRM/KMS, zero-copy, EGL detile on NVIDIA)
and injects input through two uinput devices it creates once at start. `cua` is the
unprivileged client with a CLI, an MCP server and a [live planner](#live-planner).

Basic capture and input work below GNOME Wayland, KDE, Xfce and X11, including
the greeter and lock screen. Desktop integrations supply layout, keyboard and
focus information when available. The live planner checks the active user
and lock state. RustDesk can run alongside kmscua with independent input devices.

Measured on a Jetson Orin (GNOME 42 Wayland, 3840x2160, nvidia-drm):

| Operation | Time |
|---|---|
| scanout grab with cursor, BGRX to RGBA | 12-20 ms |
| downscale 4K to 1920 or 1568 px + PNG | 15-22 ms |
| downscale to 1280 px + PNG | 9-11 ms |
| downscale to 2576 px + PNG | 45-50 ms |
| screen recording | 1080p at 15 fps, hardware H.264, zero dropped frames |

Why this route and not the others: [docs/prior-art.md](docs/prior-art.md).

## Install

```
packaging/install.sh                # builds (on Jetson with cuad/jetson), installs, creates group kmscua, enables cuad.service
cua doctor                          # everything should say true
cua screenshot -o shot.png --max-side 1280
cua click 1920 24 && cua key escape
claude mcp add kmscua -- /usr/local/bin/cua mcp
```

`cua --version` and `cuad --version` print the version with the git hash (`-dirty` when
built from an edited tree), build time, profile and target. `cua doctor` shows its own
build and the daemon's and warns when they differ: after `install.sh` or a manual
install the daemon keeps running the old binary until `systemctl restart cuad`.

For oh-my-pi, add to `~/.omp/agent/mcp.json`:

```json
{ "mcpServers": { "kmscua": { "type": "stdio", "command": "/usr/local/bin/cua", "args": ["mcp"] } } }
```

Requirements: a DRM card with an active CRTC, kernel `uinput` (L4T ships without it; a
DKMS-style build is in the TODO), root for `cuad`, `wl-clipboard` or `xclip` in the
session for clipboard fallback, `ffmpeg` for contact sheets and frame extraction, and for
recording a GStreamer H.264 encoder (`nvv4l2h264enc` on Jetson, `nvh264enc`, `x264enc` or
`openh264enc` elsewhere). On Jetson, `cargo build --release --features cuad/jetson` adds a
zero-copy recorder that needs no GStreamer: the scanout dma-buf goes through the VIC and NVENC
(`src/jetson/`), about 10% of one core at 30 fps against well over a full core for the RGBA
path. It is used when the scanout imports, else recording falls back to GStreamer;
`--record-codec jetson-zc` forces it.

## Live planner

`cua live` asks a vision model for the next gesture. By default it prints the
suggestion and exits. The [Go worker](worker/README.md) reuses Dive Makeup's
Classic planners. It stays alive for one task. Rust selects frames, maps
points to the desktop, checks proposals and handles input. No API key is
needed by the daemon.

Build from a checkout with the libdrmtap submodule initialized and Go 1.22+
installed. The Rust client and daemon still build without Go.

```sh
cargo build --release --locked -p cua -p cuad --features cua/live-stream
(cd worker && CGO_ENABLED=0 go build -o ../target/release/cua-planner .)
```

For a system install, `KMSCUA_LIVE=1 packaging/install.sh` includes the worker
and its license files. Restart an older running daemon after upgrading.
The worker defaults to the executable beside `cua`. Use `--worker` only with a
trusted binary. The worker runs as your user without a sandbox.

Try a file first. This sends the image to the selected endpoint and never
accesses the desktop. Set `KMSCUA_API_KEY` in the environment for authenticated
requests. The worker honors `HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` and their
lowercase equivalents.

```sh
target/release/cua live --image panel.png --provider responses \
  --endpoint https://api.openai.com/v1/responses --model gpt-5.4-mini \
  'Where would you click to apply the changes?'
```

For a desktop, select one active connector from `cua displays`. Use the complete
model endpoint. Unset the key when switching to an unauthenticated local
server. The worker forwards a configured key even to loopback.

```sh
cua displays
env -u KMSCUA_API_KEY cua live --display DP-1 \
  --endpoint http://127.0.0.1:8000/v1/chat/completions --model my-vision-model \
  'Where is the settings menu?'
```

* **Data sent** includes the goal, a cursorless JPEG of the selected monitor
  or crop, and recent step summaries. Everything visible can be included.
  There is no redaction. A planner can request crops within that monitor.
  The defaults are 1280 pixels on the long side and eight planner turns per task.
* **Desktop checks** require an updated `cuad`, an active local graphical
  session owned by the caller on seat0, and an unlocked report from logind.
  Lock reporting depends on the compositor. Stop any recording first because
  the daemon defers hotplug detection while recording. Run `cua layout` after
  rearranging monitors.
* **Control** requires `--execute` and a separate confirmation for every
  gesture. Use an SSH terminal so the prompt and your response stay off the
  selected screen and do not steal focus. Review the actual coordinates,
  keys and text. Press Enter to decline or Ctrl+C to interrupt. Text can
  use the clipboard and replace its contents. Keyboard input requires a
  stable AT-SPI focus identity. Pointer input can work without AT-SPI.
  The controller rejects a changed JPEG before input, even for a blinking
  caret. The daemon checks the layout revision. Neither check is atomic
  with delivery to an app. Other input can still interfere. A changed image
  alone cannot confirm that an action succeeded.
* **Optional continuous capture** uses `--stream --fps 12` on the primary
  output. It needs the `cua/live-stream` build feature and an explicit
  `cuad --stream-user USER` or `KMSCUA_STREAM_USER` grant in addition to
  socket access. Grant this only to a fully trusted user. Raw DMA-BUFs can
  remain accessible after disconnect and can be repainted by the compositor.
  The daemon allows one stream, passes one descriptor per frame and waits for
  consumer credit. Conversion runs in the client on the exporting GPU.
  Only requested images go to the planner. Omit `--stream` to use ordinary
  on-demand JPEG capture, including on secondary displays.

### Recent visual history with GPT-6.3 Astra

With the stream grant above, add `--lookback 2` to offer the planner a
two-second window of recent screen activity. This is optional and requires
the Responses provider, `gpt-6.3-astra` and `--stream`.

```sh
target/release/cua live --display DP-1 --stream --fps 12 --lookback 2 \
  --provider responses --model gpt-6.3-astra --max-steps 3 \
  --endpoint https://api.openai.com/v1/responses \
  'Watch for the build to finish and tell me whether it passed.'
```

* Rust keeps 1–6 seconds in memory at up to 4 fps, with at most 768 pixels
  on the long side. The first turn waits for this buffer to fill. Capture
  continues while the model is working.
* Each full-display turn freezes a window for the Go worker. The current
  screenshot goes to the endpoint immediately. The worker answers
  [client-side video reads](https://developers.openai.com/api/docs/guides/tools-video-understanding#read-video-in-your-app)
  from that window. The model may request the entire clip. No audio or
  video file is required. A zoomed follow-up sends just the crop.
* Astra can request another observation without sending input. Each such
  turn counts toward `--max-steps`. One turn can use up to four HTTP requests
  including replay of earlier results, and return up to 24 historical frames
  across reads. This can increase latency and API costs. Events between
  windows can be missed if inference takes longer than the window.
* Only the latest screenshot defines action coordinates. Approval and
  fresh-scene checks still apply.

See [live session design](docs/live-session.md) for the remaining work on
voice, human takeover and a Waywire private desktop.

## Direct Skydive sessions

`cua skydive` streams H.264 and typed instructions over WebRTC. The
defaults are a local simulator and view-only access. No microphone or
audio playback is used. See [Skydive on Linux](docs/skydive-linux.md)
for interactive guidance, GNOME annotations, physical takeover and
background tasks on a private Wayland desktop.

In [two checks on a proxy exit](docs/live-session.md#isolating-the-platform-rejection),
the hosted service rejected `linux` and confirmed a session with `macos`.
An [exit-side desktop test](docs/live-session.md#gnome-browser-experiment)
verified hosted visual reasoning on Wayland using a temporary adapter.
The integrated controller also [passed two runs of a visual test](docs/live-session.md#hosted-scanout-lab)
on private Sway desktops. [Try the GTK test offline](docs/private-desktop.md#scanout-lab)
with `private-desktop/smoke --calibrate`.

For local DTLS stalls, [deploy a Pion exit](docs/skydive-exit.md) and
pass `--exit SSH_ALIAS` to the controller. The exit sees video, prompts
and events. This option requires a relayed SSH connection and a pinned
public address. The [API planner](#live-planner) remains independent.

The optional helper builds separately with Rust and a C++ compiler for
OpenH264. These commands build both binaries and test synthetic video with
a scripted peer. No credentials, running daemon or desktop are needed for
this test.

```sh
cargo build --release --locked -p cua -p cuad --features cua/live-stream
cargo build --release --locked --manifest-path skydive/Cargo.toml
cp skydive/target/release/cua-skydive target/release/
target/release/cua skydive --synthetic 'Describe the moving shape'
```

The simulated peer verifies video delivery and proposes a click at (100, 80).
The client should report three frames and one rejected gesture at default
settings. For a system install use `KMSCUA_SKYDIVE=1 packaging/install.sh`.
Set `KMSCUA_PION=1` to build and install the Skydive helpers and both
Go peers. Installation does not deploy to an exit, enable the GNOME
extension or grant DMA-BUF access. Add `KMSCUA_LIVE=1` for the Go planner.

### Interactive guidance and control

Try the local simulator first. Enter a second instruction, then
`:pause`, `:resume describe it again` and `:stop` on separate lines.

```sh
target/release/cua skydive --synthetic --interactive 'Describe the square'
```

For a hosted session add `--connect` after configuring the proxy below.
Choose exactly one of `--synthetic`, `--display CONNECTOR` or
[`--private DIR`](docs/private-desktop.md). The [GNOME extension](docs/gnome-overlay.md)
supports `--overlay controls` with a masked top strip or `--overlay ink`
with live drawings visible in the captured video.

**Adding `--execute` authorizes automatic input** on the selected physical
or private desktop, without per-gesture prompts. It requires `--interactive`
and `--connect`. Use a disposable session and a separate control terminal.
The default budget is 40 attempts. Physical activity or monitor loss
pauses a controlled physical session. See [input limits and recovery](docs/skydive-linux.md#input-and-takeover)
before enabling it.

### Hosted connection checks

The helper requires a trusted local IPv4 proxy that supports HTTP CONNECT
and unauthenticated SOCKS5 UDP ASSOCIATE on the same port. Choose a
dedicated mixed listener with a fixed upstream and no direct routing rules.
The example port is illustrative. The client ignores system proxy settings
and `NO_PROXY`. Missing proxy configuration stops startup.

```sh
export KMSCUA_SKYDIVE_PROXY=127.0.0.1:36101
target/release/cua-skydive --check-proxy
```

This check sends a STUN binding request through the proxy and checks
the outgoing WebRTC offer locally. It needs no credentials. If the proxy
cannot resolve `stun.l.google.com`, set `KMSCUA_SKYDIVE_STUN` to a trusted
IPv4 address and port such as `74.125.250.129:19302` and repeat the check.
This address worked during testing and can change. The helper never falls
back to a direct DNS or UDP request. A proxy can still choose to route
traffic directly, so verify its configuration.

**Adding `--connect` uses your Codex ChatGPT sign-in and may consume account
usage.** It contacts an unofficial endpoint and requires Skydive access.
The first command below checks setup without sending a prompt or video.
Only try the synthetic preview if the setup check confirms session creation.

```sh
target/release/cua-skydive --connect --check-connection
target/release/cua skydive --connect --synthetic --seconds 12 --fps 8 \
  'Describe the shape in a short label'
```

Both commands accept `--macos-compat` to declare `macos` in the computer
protocol. The default is the actual OS. For a GNOME desktop, `--gnome`
adds Linux and Super key instructions to the session context, independently
of the protocol setting. Use `--notify` to show the last nonempty reply via
`notify-send` after capture ends. Desktop notifications may be visible to
other people and can include text from your screen.

Replace `--synthetic` with `--display DP-1` to select the primary connector
from `cua displays`. The [stream grant and seat checks](#live-planner) apply.
With `--connect`, everything on that display can be shared without redaction.
The default limit is 30 seconds of connected time at up to 12 fps, or
300 seconds with `--interactive`.
For a Cage OpenVPN namespace see the [tunnel check and results](docs/live-session.md#testing-through-cage-openvpn).

### Optional Pion peer

Build the separate [Go peer](skydive/pion/main.go) with Go 1.24 or later.
The first run checks Pion against a local Rust answerer. The second tests
STUN through the configured proxy. Both run without ChatGPT credentials.

```sh
(cd skydive/pion && CGO_ENABLED=0 go build -mod=readonly -o ../../target/release/cua-pion .)
target/release/cua-skydive --pion
target/release/cua-skydive --pion --check-proxy
```

For a single hosted setup check using ChatGPT account usage, run
`target/release/cua-skydive --pion --connect --check-connection`.
This probe stops at a matching session ID and sends no prompt or media.
For a video preview, pass `--pion` to the **controller** instead.
The first example runs locally. The second shares the selected desktop
with Skydive and consumes account usage.

```sh
target/release/cua skydive --pion --synthetic 'Describe the moving shape'
target/release/cua skydive --pion --connect --macos-compat --gnome --notify \
  --display DP-1 --seconds 15 --fps 6 'Describe the screen in a short label'
```

## Layout

```
crates/proto   wire protocol + blocking client: u32 length-prefixed JSON, binary payload after
crates/stream  DMA-BUF transport and unprivileged render client
worker/        Go vision planner adapted from Dive Makeup
skydive/       optional Rust WebRTC helper, Pion peers and exit launcher
overlay/       GNOME Shell 51 controls, drawing canvas and bridge
private-desktop/ headless Sway launcher and offline GTK fixture
crates/cuad    root daemon
               capture.rs   libdrmtap grab, cursor composite, crop, resize, encode
               input.rs     uinput absolute pointer + keyboard; every request atomic
               keymap.rs    US layout and xdotool key names
               recorder.rs  fixed-rate frame loop into a gst-launch child, MP4 out
               jetson/      (feature `jetson`) scanout -> VIC -> NVENC shim, minimal MP4 muxer
               server.rs    unix socket loop + capture worker thread
crates/xcua    the same tools over X11 in one unprivileged process (Xvfb, XTEST, no cuad)
crates/cua     client; also the library kmscua_mcp (feature `atspi`, default on)
               main.rs      CLI
               live.rs      observations, planner process and confirmed gestures
               wayland_keymap.rs  session XKB map for typing
               lib.rs       serve_stdio, typing with clipboard fallback, doctor
               backend.rs   Backend trait: who answers the requests (cuad's Client, or in-process)
               mcp.rs       MCP server (rmcp), coordinate mapping, wait/record extras
               video.rs     ffmpeg contact sheets, frames, scene changes, timeline sidecar
               stills.rs    recordings as a directory of JPEG stills (layout contract)
               session.rs   finds the user's Wayland/X/D-Bus env from /proc
               layout.rs    reads the monitor arrangement from Mutter, pushes it to cuad
               handedness.rs which physical button is primary (GNOME, KDE, sway, Hyprland)
third_party/libdrmtap   vendored MIT library with the Tegra cursor EGL fallback patch
packaging/     systemd unit + install script
docs/          prior art, vendor tool shapes
```

## How it works

**Capture.** `drmtap_grab_mapped` returns the current scanout as tightly packed BGRX (EGL
detiles block-linear buffers on NVIDIA). The hardware cursor lives on its own KMS plane,
so it is read separately and composited with premultiplied alpha. Frames are cropped and
downscaled in two stages, an integer box filter with rows split across cores for the
bulk of the reduction and [`fast_image_resize`](https://github.com/Cykooz/fast_image_resize)
(NEON, rayon) for the residual so `max_side` is exact, then encoded to PNG (fast zlib
level, Sub filter, about 1 MB for a 1080p desktop) or JPEG. The `image` crate's own
resampler was measured at 134 ms for 4K to 1080p; see the pipeline table in
[docs/prior-art.md](docs/prior-art.md#image-pipeline-measured).

**Input.** The pointer is a uinput device with `ABS_X`/`ABS_Y` whose range equals the
union of the active displays, so `ABS(x, y)` lands on scanout pixel `(x, y)`, the same
pixel the screenshot shows. The keyboard advertises `KEY_ESC..=KEY_MICMUTE` only:
advertising `BTN_*` codes gets the device tagged as a joystick and libinput drops it.
Composite actions track and release their own presses on error or client
disconnect. Explicit down/up commands can hold controls across requests.
The daemon serializes requests. Other input devices can interleave events.

**Recording.** A capture worker thread owns the DRM context. While recording it grabs a
frame every tick, box-downscales by an integer factor (4K to 1080p is a 2x2 average) and
writes raw RGBA to `gst-launch-1.0 fdsrc ! rawvideoparse ! <encoder> ! h264parse ! mp4mux`.
One frame per tick, the previous frame repeated if a grab is late, so video time equals
wall time. Closing the pipe sends EOS and the MP4 trailer is written. GStreamer runs out
of process; nothing from it or from the NVIDIA stack is linked into the root daemon.

**Several monitors.** DRM knows each CRTC's mode and nothing about where the monitors
sit next to each other or at what scale; compositors give every CRTC its own
framebuffer, so all of them report offset (0,0). The arrangement lives in the compositor,
and `cua layout` reads Mutter's `DisplayConfig`
over D-Bus and pushes the logical rectangles to `cuad` (the MCP server does this at
start). From them the daemon builds one *desktop space*: the primary monitor 1:1 with its
scanout, every other monitor resampled by the ratio of the two pixel densities, placed
where the compositor puts it. A screenshot grabs every CRTC the region touches and
stitches them; the pointer's ABS range is the desktop rect. That works because
compositors map an absolute device linearly across the whole logical desktop, so
`ABS(x, y)` lands on desktop pixel `(x, y)` on every monitor at once. Only the layout's
proportions matter, which is why the same numbers would work from xrandr too. With one
monitor, or before a layout arrives, desktop space is the first scanout and nothing
changes. `switch_display` crops screenshots to one monitor when a window on a small side
monitor needs more pixels. GNOME only so far; rotated outputs are refused with a message.

**Privilege.** `cuad` needs `CAP_SYS_ADMIN` for `drmModeGetFB2` and rw `/dev/uinput`. It
listens on `/run/kmscua/cuad.sock`, mode 0660, group `kmscua`, chowned to the installing
user via a systemd drop-in so no re-login is needed. Recordings land in
`/var/lib/kmscua/recordings`, owned by that user.

## Agent interface (MCP)

The tool surface copies the flat tool family of Anthropic's `computer_toolset_20260801`
and Claude Code's own computer-use MCP: same names, same parameter spellings, same return
conventions. Actions answer `OK`, `screenshot` answers with the image only,
`cursor_position` answers `X=…, Y=…`, and `computer_batch` runs the legacy action enum
and stops at the first failure. Details and the other vendors' shapes:
[docs/vendor-tool-shapes.md](docs/vendor-tool-shapes.md).

| Tool | Params |
|---|---|
| `screenshot` | → image; the image later coordinates refer to |
| `zoom` | `region: [x0, y0, x1, y1]` → magnified image; coordinates still refer to the full screenshot |
| `left_click` `right_click` `middle_click` `double_click` `triple_click` | `coordinate: [x, y]`, `text` = modifiers held during the click |
| `left_click_drag` | `coordinate`, `start_coordinate` (omit = current cursor), `text` |
| `mouse_move` | `coordinate` |
| `left_mouse_down` `left_mouse_up` | none |
| `cursor_position` | none → `X=…, Y=…` |
| `scroll` | `coordinate` (omit = current cursor), `scroll_direction`, `scroll_amount`, `text` |
| `type` | `text` (Wayland keymap when available, clipboard fallback) |
| `key` | `text` xdotool chord, `repeat` |
| `hold_key` | `text`, `duration` |
| `wait` | `duration` → screenshot |
| `computer_batch` | `actions: [{action, coordinate, start_coordinate, text, scroll_direction, scroll_amount, duration, repeat, region}]` |
| `switch_display` | `display`: connector name, `primary` or `all` → screenshot of that monitor; later coordinates refer to it |

Left means the primary button and right the secondary. The compositor applies a
left-handed setting to the virtual pointer like to any mouse, so `cua` reads it (KWin's
per-device `leftHanded`, GNOME's `org.gnome.desktop.peripherals.mouse left-handed`,
sway's `get_inputs`, Hyprland's `input:left_handed`) and swaps before sending; `doctor`
shows the answer under `buttons`. Where none of those apply, set
`KMSCUA_BUTTONS=swapped` (or `normal`) in the MCP server's environment. The CLI's
`click`/`drag` take `--button primary|secondary` (the default, resolved the same way) or
`left|right|middle` for a physical button.

Extras that no vendor ships, kept as separate tools so the trained vocabulary stays
intact. Every mutating action also accepts `settle: true` to append the settled screenshot.

| Tool | Returns |
|---|---|
| `wait_for_stable {region, quiet_ms, timeout_ms, threshold}` | "settled after 0.9s" or "timed out" + screenshot |
| `wait_for_change {region, timeout_ms, threshold}` | "changed after 0.4s" or "timed out, no change" + screenshot |
| `record_start {name, fps, max_side, max_seconds}` | path, size, codec; every later tool call is stamped into a timeline |
| `record_mark {note}` | stamps free text into the timeline |
| `record_stop {sheet, tiles}` | manifest + numbered timeline + contact sheet; writes `<name>.json` beside the MP4 |
| `record_frames {path, at[], every, scene, region, between[i,j], max, max_side, sheet}` | stills with timestamps, or one tiled sheet; with `scene` every frame of `region` is compared and the runs of changed frames are listed |
| `record_status`, `doctor` | text |
| `get_focused` | active app, window title, focused element with its exact text and caret (AT-SPI, read-only) |

The model never receives a video. It gets a manifest, stills, and a timeline, which is
what Playwright traces, browser-use, Cua and the GUI-agent papers converge on. The
manifest (`<recording>.json`) carries the wall-clock start with milliseconds, the
scanout size and scale, fps, codec, frame and drop counts, and the timeline with
wall-clock stamps, so a recording lines up with application logs and screen coordinates
map to video pixels later. `cua record info` prints it. The
timeline is also written beside the MP4 as `<name>.timeline.jsonl`.

Screenshots default to 1920 px on the long side (`cua mcp --max-side N`), Anthropic's
documented cost/accuracy balance; the models accept up to 2576 px.

## CLI

```
cua screenshot [-o f] [--max-side N] [--jpeg] [--no-cursor] [--region x,y,w,h]
cua click X Y [--button right] [--count 2]      cua move X Y
cua drag X1 Y1 X2 Y2                            cua scroll X Y --dy 3
cua key ctrl+shift+t                            cua type "hello"
cua cursor | displays | status | wake | doctor
cua layout [--clear] [--dry-run]                push the compositor's monitor arrangement
cua record start [--name n] [--fps 15] [--max-side 1920] [--max-seconds 600]
cua record stop [-o out.mp4] | status
cua record sheet rec.mp4 -o sheet.png --tiles 6
cua record frames rec.mp4 --scene 0.005 --region 880,300,2120,1800 --sheet --out-dir frames/
cua record changes rec.mp4 --region 880,300,2120,1800 --threshold 0.005 [--json]
cua record info rec.mp4
cua mcp [--max-side 1920] [--tools all|core]
```

`record changes` compares every frame of the region with the one before it and prints the
runs of changed frames, so a one-frame flicker is found without extracting anything.
This is the same detector `record_frames … scene` uses in the MCP.

**Context cost.** Claude Code loads MCP tool schemas lazily, so the whole server costs
about one line per tool name until a tool is used. A harness that loads every schema up
front pays about 18k characters for `--tools all`; `--tools core` keeps the 19
vendor-shaped tools (11k) and leaves recording, `wait_for_*` and `get_focused` to the
CLI, which the agent reads with `--help` only when it needs them.

Coordinates on the CLI are scanout pixels. `cuad --check` grabs one frame and creates
the input devices without serving; `cuad --no-record`, `--record-codec`, `--record-dir`
control recording.

## Virtual desktop

An agent can get its own desktop next to yours, captured and driven by the same tool:
`vkms` (the kernel's virtual KMS driver) provides a second DRM card, weston runs on it
with the pixman renderer on its own seat, and a second `cuad` serves it.

```sh
packaging/virtual/install.sh            # vkms.ko, udev seat rule, weston + cuad units
export WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0   # apps go here
export KMSCUA_SOCKET=/run/kmscua-virtual/cuad/cuad.sock        # cua and the MCP too
claude mcp add kmscua-virtual -e KMSCUA_SOCKET=$KMSCUA_SOCKET -e WAYLAND_DISPLAY=$WAYLAND_DISPLAY -- /usr/local/bin/cua mcp
```

Input devices are routed by udev seat, so the real session never sees the agent's
keyboard. Design, the two Jetson quirks (5.18 vkms sources on a 5.15 tree, a libseat
`O_NONBLOCK` shim) and limits: [docs/virtual-desktop.md](docs/virtual-desktop.md).

## Sandboxes without a GPU (xcua)

`xcua` serves the same MCP tools from one unprivileged process with no daemon and no
socket of its own: it owns an Xvfb (or attaches to the X server `--display` names), captures
the root window with `GetImage` (MIT-SHM through a memfd with `--shm`), composites the
XFIXES cursor, and injects input through XTEST. It links no libxcb and builds as a
static musl binary, for agent cells with no GPU, DRM, uinput or listening ports, and for
bwrap sandboxes.

```
xcua up [--size 1920x1080]          # start Xvfb (or reuse xcua's); writes `export DISPLAY=:N` to the env file
. ~/.local/state/xcua/env && xterm & # apps the agent starts read the env file
claude mcp add xcua -- xcua mcp      # auto-ups if xcua's Xvfb is not running
xcua screenshot -o shot.png | doctor | status | down
xcua --display :1 doctor             # an existing server for this run only; `--display env` = $DISPLAY
xcua --display :1 up                 # record :1 as the display to use, until `xcua down`
```

`xcua` never uses the shell's `$DISPLAY` on its own: without `--display` every command
uses xcua's own Xvfb, starting one when needed, so an agent cannot land on the user's
screen because a shell exported it. `--display` on any command but `up` is for that run
only and leaves the state dir alone; `up --display` records the attach, and refuses
while xcua's own Xvfb runs. An Xvfb started by `xcua up` (or by `screenshot` or
`doctor`) stays until `xcua down`. One that `xcua mcp` started is shared by every `mcp`
that finds it and stops when the last one leaves; an `mcp` killed with SIGKILL is
pruned by the next, which adopts the Xvfb. If the Xvfb dies under a running `mcp`, it
reconnects (starting a new one) and retries reads once; input is never replayed onto a
new server: the request answers "the display was restarted; relaunch your apps". A
lock in the state dir (10 s deadline, an O_EXCL file where there is no `flock`)
serializes all of this, so concurrent `xcua up`s start one Xvfb. xcua knows its Xvfb
by a random `_XCUA_NONCE` property on the root window, so this works without `/proc`
(bwrap `--tmpfs /proc`); signals need `/proc` to confirm pid and start time, or, without
it, a live pid and a matching nonce, and are then never escalated past SIGTERM (the
residual risk, a state dir shared across pid namespaces, is in `xvfb.rs`). A display
xcua only attached to is never marked; restarts there are noticed through a private atom
interned at connect. Every probe of a display gives up after 2 s, so a stopped Xvfb
cannot hang `up`, `down` or an exiting `mcp`; xcua's own Xvfb is probed for 10 s before
`up` acts, and is replaced only if `/proc` shows it stopped, never because a busy
moment made it miss one probe. `--display` takes `:N` only (x11rb maps socket paths
to `:0`). State (env file, pidfile with the Xvfb's start time, nonce, owner,
users, Xvfb log, recordings) lives in `--state-dir`, default `$XDG_STATE_HOME/xcua`.

With no window manager, every click gives the top-level window under the pointer the
keyboard (menus and other override-redirect windows excepted). `type` takes any Unicode
text: characters outside the keymap are bound to a spare keycode for the request
(xdotool's trick), so no clipboard tool is needed. Recordings are JPEG stills, written
only when the picture changed, capped at 200 MB each (`XCUA_RECORD_MAX_MB`), stopped
when the disk has under 64 MB free, the newest 5 kept.

Without MCP (an agent that can only run shell commands), the same tools are one-shot
verbs: `xcua screenshot -o s.png --max-side 1280`, `xcua click 640 400`, `xcua type …`,
`xcua key ctrl+l`, `xcua wait-stable`, `xcua batch '<computer_batch json>'`,
`xcua record start|mark|stop|frames` (a detached recorder), `--json` on all. Their
coordinates are pixels of the last `xcua screenshot`, mapped through
`<state>/view.json` exactly as the MCP tools map them. `skills/xcua/SKILL.md` teaches
an agent the loop.

Building the static binary: build xcua on its own. A workspace build unifies features,
so `cua`'s default `atspi` (zbus, D-Bus) would be compiled into xcua too.

```
rustup target add x86_64-unknown-linux-musl
cargo build -p xcua --release --target x86_64-unknown-linux-musl
# target/x86_64-unknown-linux-musl/release/xcua: static-pie, about 7 MB stripped
```

Xvfb itself must be installed (`apt install xvfb`, `pacman -S xorg-server-xvfb`); xcua
does not bundle it. Without root, one way on Debian or Ubuntu is to unpack the packages
into the persistent directory: `apt-get download xvfb xserver-common x11-xkb-utils`
plus the libraries `ldd Xvfb` reports missing, then `dpkg -x <deb> ~/opt/xvfb` for each,
and put `~/opt/xvfb/usr/bin` on `PATH` and its lib directories on `LD_LIBRARY_PATH`.
Xvfb runs `xkbcomp` to build its keymap; if it fails to start, `xvfb.log` in the state
dir says why. (Not tested in a cell here.)

## Limitations

- **Pixels first, almost no window metadata.** kmscua does not know where windows are.
  Input goes to whatever the compositor thinks is focused, screenshots are the whole
  scanout, and there is no per-window crop or app scoping. The one exception is
  `get_focused`, which asks AT-SPI for the active app, the window title and the focused
  element's exact text: enough to verify what was typed without a `zoom`, not an
  element tree. GTK, Qt and VTE answer well, Electron needs its accessibility flag,
  Flutter, GL and video answer with nothing useful. AT-SPI positions on Wayland are
  window-relative and cannot be mapped to the screenshot, so they are not reported.
- **X11 is not cuad's target.** It works there too (the scanout is below X), but X11
  already has `xdotool`, `xwd`, `wmctrl` and XTEST with window awareness; cuad brings
  nothing they lack. Where X is all there is (a sandbox with no GPU), use `xcua`.
- **Needs a KMS scanout.** Root or `CAP_SYS_ADMIN`, an active CRTC on a DRM card.
  Headless works through `vkms` (see Virtual desktop); no VM guests whose scanout is
  host-rendered (virgl), no nested compositors, no remote sessions. A blanked output
  captures black; `cua wake` nudges it.
- **Multi-monitor needs the compositor's layout, and only GNOME is asked.** Without it
  (`cua layout` not run, another compositor) only the first CRTC is captured and, with
  two monitors, pointer coordinates are off everywhere, because the compositor spreads
  the ABS range over the whole desktop; `cua doctor` says so. Rotated outputs are
  refused. The side monitors are resampled into the primary's pixel density for the
  full-desktop view; `switch_display` or `zoom` read them at native resolution.
  (xcua reads the layout from the X server's RandR monitors and needs none of this.)
- **Typing depends on the reported layout.** The default client reads the
  Wayland XKB keymap for `type` and falls back to US key positions if unavailable.
  When the active group is unknown it uses mappings common to every group.
  Unmapped text needs clipboard access and a known paste shortcut. Named
  shortcuts such as `cua key ctrl+s` still use physical US key positions.
  xcua reads the X server's own map.
- **Compositor shortcuts win.** Super, Alt+Tab and friends are handled by the compositor
  before any app sees them, the same as for a physical keyboard.
- **Cursor calibration takes two moves.** When both DRM hotspot properties
  are absent, the daemon estimates the offset from two distinct settled
  absolute moves with the same cursor shape. Estimates reset on layout
  changes. Until then, and with older helpers reporting zero, the cursor
  position can be off by the hotspot. The hardware plane can lag a move.
- **It is not a sandbox.** Anyone who can connect to the socket controls the seat,
  including the lock screen and the greeter. The group and the socket mode are the
  whole boundary. Do not put the socket in a group that untrusted processes share.
- **Recording has no audio** and depends on GStreamer plus an H.264 element; contact
  sheets and frame extraction depend on `ffmpeg` on the client side.
- **Rotated or HDR outputs are untested.** libdrmtap has tone-mapping and the frame
  comes out in scanout orientation; neither has been exercised here.

## Not yet

See [TODO.md](TODO.md). The big one is the Codex profile (app-scoped, accessibility-first,
`get_app_state` with a numbered AT-SPI tree). It is fully specified and deliberately not
built: Claude models are trained on pixels, Codex on the macOS AX grammar, so a Linux
tree is a reading aid for the one and an unfamiliar dialect for the other. `get_focused`
is the reading aid; the tree waits for a model that is trained on it.

## License

MIT. `third_party/libdrmtap` is MIT, copyright Mariano Abad; see `LICENSE.libdrmtap`.
