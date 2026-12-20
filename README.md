# kmscua

Computer use for Linux — across physical DRM/KMS desktops, rootless private
Wayland sessions, and X11 sandboxes — with one unified CLI, MCP server,
autonomous vision-action runner, and multimodal decision CLI.

Measured on a Jetson Orin (GNOME 42 Wayland, 3840×2160, `nvidia-drm`):

| Operation | Time |
|---|---|
| scanout grab with cursor, BGRX to RGBA | 12–20 ms |
| downscale 4K to 1920 or 1568 px + PNG | 15–22 ms |
| downscale to 1280 px + PNG | 9–11 ms |
| downscale to 2576 px + PNG | 45–50 ms |
| screen recording | 1080p at 15 fps, hardware H.264, zero dropped frames |

Why this route and not the others: [docs/prior-art.md](docs/prior-art.md).

---

## 1. Desktop Backends

Every interface above (`cua` CLI, MCP server, `cua live`, `cua decide`,
`cua skydive`) runs over the shared [`kmscua_mcp::Backend`](crates/cua/src/backend.rs)
seam. Pick the isolation level that fits the task:

### Physical KMS (`cuad`)

`cuad` runs as root, reads the GPU scanout below the compositor through
[libdrmtap](https://github.com/fxd0h/libdrmtap) (DRM/KMS, zero-copy, EGL detile
on NVIDIA), and injects input through two `uinput` devices created once at
start. Capture and input work under GNOME Wayland, KDE, Xfce, X11, the greeter,
and the lock screen, and coexist cleanly with RustDesk.

* **Capture**: `drmtap_grab_mapped` grabs tightly packed BGRX; the hardware
  cursor plane is read and alpha-composited separately. Downscaling uses a
  multi-threaded integer box filter followed by `fast_image_resize` (NEON /
  rayon) and fast PNG/JPEG encoding.
* **Multi-monitor**: DRM reports every CRTC at `(0, 0)`. `cua layout` reads
  Mutter's `DisplayConfig` over D-Bus (done automatically at `cua mcp` start)
  and builds one unified desktop coordinate space with the primary monitor 1:1.
* **Recording**: grabs frames at a fixed rate into an out-of-process
  `gst-launch-1.0` H.264 pipeline (`nvv4l2h264enc`, `nvh264enc`, `x264enc`, or
  `openh264enc`), or zero-copy VIC + NVENC on Jetson (`--features cuad/jetson`).
* **Privilege**: `cuad` requires `CAP_SYS_ADMIN` (for `drmModeGetFB2`) and
  read/write `/dev/uinput`. It listens on `/run/kmscua/cuad.sock` (`0660`,
  group `kmscua`).

### Rootless Private Wayland (`--private <DIR>`)

[`private-desktop/start`](private-desktop/start) launches an isolated headless
Sway compositor, private D-Bus session bus, and target application with its own
`0700` control socket (`control.sock`) — no root, no `cuad`, and zero contact
with the physical seat.

`PrivateDesktop` (`crates/cua/src/private_desktop.rs`) is a first-class
`kmscua_mcp::Backend`. Pass global `--private <DIR>` (or set `KMSCUA_PRIVATE`)
to drive it through **any** `cua` interface:

```sh
private-desktop/start /tmp/priv-demo --size 1280x720 -- private-desktop/demo &
cua --private /tmp/priv-demo doctor
cua --private /tmp/priv-demo screenshot -o shot.png
cua --private /tmp/priv-demo click 400 300
cua --private /tmp/priv-demo type "Hello Unicode 🚀" && cua --private /tmp/priv-demo key enter
cua --private /tmp/priv-demo focused
cua --private /tmp/priv-demo mcp
```

`--private` supports native Unicode typing, right-handed buttons, Sway window
focus reporting, `cua live --execute`, `cua decide`, and `cua skydive`.
Hardware-only verbs (`layout`, `wake`, `record`) exit with a clear error when
`--private` is active. See [docs/private-desktop.md](docs/private-desktop.md).

### Static X11 Sandboxes (`xcua`)

`xcua` serves the same MCP tools and one-shot CLI verbs from a single
unprivileged process with no daemon and no socket: it manages a private `Xvfb`
(or attaches to `--display :N`), captures via `GetImage` / MIT-SHM + XFIXES
cursor, and injects input via XTEST with dynamic Unicode keysym binding. It
builds as a static musl binary (~7 MB) for GPU-less containers and `bwrap`
sandboxes.

```sh
xcua up [--size 1920x1080]          # start Xvfb; writes DISPLAY=:N to ~/.local/state/xcua/env
. ~/.local/state/xcua/env && xterm &
claude mcp add xcua -- xcua mcp
xcua screenshot -o shot.png && xcua click 640 400 && xcua down
```

Build standalone to avoid pulling D-Bus/AT-SPI features from the workspace:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build -p xcua --release --target x86_64-unknown-linux-musl
```

### Virtual KMS (`packaging/virtual`)

For an isolated KMS desktop on a dedicated seat without touching the primary
monitor, `packaging/virtual/install.sh` loads `vkms.ko` and runs Weston + a
second `cuad` on its own seat (`KMSCUA_SOCKET=/run/kmscua-virtual/cuad/cuad.sock`).
See [docs/virtual-desktop.md](docs/virtual-desktop.md).

---

## 2. Interfaces

### One-Shot CLI

```sh
cua [--private DIR | --socket PATH] doctor | status | displays | cursor | focused
cua providers [--config PATH] [--json]
cua screenshot [-o shot.png] [--max-side 1280] [--jpeg] [--no-cursor] [--region x,y,w,h]
cua click X Y [--button primary|secondary|left|right|middle] [--count 2]
cua move X Y | drag X1 Y1 X2 Y2 | scroll X Y --dy 3
cua key ctrl+shift+t | type "hello"
cua layout [--clear] [--dry-run] | wake
cua record start|stop|status|sheet|frames|changes|info
```

### MCP Server (`cua mcp` / `xcua mcp`)

Register with Claude Code, Codex, or oh-my-pi:

```sh
claude mcp add kmscua -- /usr/local/bin/cua mcp
# Or for a private Sway session:
claude mcp add kmscua-private -- /usr/local/bin/cua --private /tmp/priv-demo mcp
```

```json
{ "mcpServers": { "kmscua": { "type": "stdio", "command": "/usr/local/bin/cua", "args": ["mcp"] } } }
```

The tool surface matches Anthropic's `computer_toolset_20260801` and Claude
Code's computer-use MCP ([docs/vendor-tool-shapes.md](docs/vendor-tool-shapes.md)):

| Tool | Params / Behavior |
|---|---|
| `screenshot` | → image (default 1920 px long side via `--max-side`); sets coordinate space |
| `zoom` | `region: [x0, y0, x1, y1]` → magnified crop (coordinates still refer to full screenshot) |
| `left_click` `right_click` `middle_click` `double_click` `triple_click` | `coordinate: [x, y]`, optional `text` modifiers, `settle: true` |
| `left_click_drag` | `coordinate`, optional `start_coordinate`, `text`, `settle` |
| `mouse_move`, `left_mouse_down`, `left_mouse_up`, `cursor_position` | pointer control (`cursor_position` → `X=…, Y=…`) |
| `scroll`, `type`, `key`, `hold_key`, `wait`, `computer_batch`, `switch_display` | scrolling, layout-aware typing (Unicode on `--private`/`xcua`, XKB + clipboard fallback on `cuad`), chords, batches, monitor focus |

Extras (omitted with `--tools core` to trim upfront schema tokens from ~18k to ~11k chars):
`wait_for_stable`, `wait_for_change`, `record_start`, `record_mark`,
`record_stop`, `record_status`, `record_frames`, `get_focused`, `doctor`.

Handedness is detected automatically from KWin, GNOME, Sway, or Hyprland
(override with `KMSCUA_BUTTONS=swapped|normal`) so `left_click` always means
the primary button.

### Autonomous Live Runner (`cua live`)

`cua live` pairs the Rust controller with the unprivileged Go worker
(`cua-planner`, see [worker/README.md](worker/README.md)) for closed-loop
desktop control over a physical monitor (`--display`), private desktop
(`--private`), or static reference image (`--image`, guidance only):

* **Providers & Config (`~/.config/kmscua/providers.toml`)**: configure custom
  or built-in providers (`gemini`, `openai`, `responses`, `openai-compat`,
  `anthropic`) and default `[roles]` in `~/.config/kmscua/providers.toml`
  (overridable via `--config <PATH>` or `KMSCUA_CONFIG`; template at
  [docs/providers.example.toml](docs/providers.example.toml)). Inspect active
  roles, endpoints, and key status without printing secrets via `cua providers`
  (or `cua providers --json`). Select models with `--model provider/model`
  (splitting on the first `/` only when the prefix matches a configured or
  built-in provider, so slashed IDs like `redpill/org/model` work) or omit
  `--model` to use `[roles].planner`. Key precedence: `KMSCUA_API_KEY` (or
  `KMSCUA_DECISION_API_KEY` for deciders) → provider `api_key` / `api_key_env`
  → standard protocol env vars (`GEMINI_API_KEY` / `GOOGLE_AI_API_KEY`,
  `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`). Proxy variables
  (`HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`) are forwarded cleanly; the worker
  runs with a cleared environment and receives only the single resolved key.
* **L0 64×36 Rec.601 Luma Grid**: post-action settling polls up to 6×150 ms
  and exits early once pixels stabilize (≤ 1 changed cell). Quiet screens do
  *not* abort — `cua live` records `submitted_screen_unchanged` (with a stall
  hint after two unchanged steps) so the agent adapts.
* **L1 Decision Models (`--decider gemini|openai`)**:
  * `--watch <CONDITION>` (plus optional `--watch-only`): uses L0 luma gating
    to skip redundant calls and fires when L1 `condition_met >= 0.70`.
  * **Done verification**: under `--execute --decider`, premature `done: true`
    claims with L1 `goal_completed < 0.50` are rejected and fed back into
    planner history (up to 2 overrides).
* **Controls & Ergonomics**: `--execute` runs autonomously without `/dev/tty`
  prompts, action budgets, AT-SPI keyboard hard-blocks, or 1-pixel caret-blink
  aborts (best-effort Sway/AT-SPI focus is passed as context). Add
  `--interactive` (`:pause`, `:resume [prompt]`, `:stop`, follow-ups),
  `--overlay controls|ink` ([GNOME Shell overlay](docs/gnome-overlay.md)),
  `--takeover` (pause on physical seat0 input), or `--stream --fps 12
  --lookback 2` (DMA-BUF rolling video history for `gpt-6.3-astra`).
  `--max-steps` defaults to `32` (range `1..=256`). See
  [docs/live-session.md](docs/live-session.md) for the full architecture and
  protocol.

```sh
# Guidance on a static image using a provider/model selector
cua live --image panel.png --model gemini/gemini-3.8-flash \
  'Where is the Apply button?'

# Autonomous execution on a private Sway desktop with L1 completion verification
cua live --private /tmp/priv-demo --execute \
  --model gemini/gemini-3.8-flash --decider gemini \
  'Type Hello in the notes field and press Enter'

# Wait for a visual condition (uses [roles].decider or defaults to gemini), then exit 0
cua live --display DP-1 --decider openai \
  --watch 'The build progress bar has disappeared and Passed is visible' --watch-only
```

### Visual & Text Decision Queries (`cua decide`)

Zero-output-token structured probability judgments using Gemini
(`gemini-decision-2`) or OpenAI (`gpt-6-luna`) decision APIs (defaults from
`[roles].decider` in `providers.toml`, or `gemini` when unset):

```sh
# Screenshot active desktop (or --private DIR / --display DP-1 / --image file.png / --no-image)
cua --private /tmp/priv-demo decide --model gemini/gemini-decision-2 \
  -q ready='Is the login form visible and ready for input?' \
  -c state:idle,loading,error='What is the current application state?' \
  --json
```

### Optional Skydive WebRTC (`cua skydive`)

Streams CPU-encoded H.264 and typed instructions over WebRTC against a local
simulator (default) or hosted Skydive (`--connect`, using Codex ChatGPT
sign-in) using the single-binary native Rust `cua-skydive` helper
(`webrtc 0.21` / `rtc 0.21`). Supports both one-shot invocations and an
**idle-standby resident daemon** (`cua skydive serve`) controlled over a local
JSONL Unix socket (`send`, `pause`, `resume`, `stop`, `status`, `shutdown`,
with automatic `--idle-ttl` drop back to 0-FPS standby and unlimited session
duration/actions by default). Works with `--synthetic`, `--display`,
`--private`, `--interactive`, `--overlay controls|ink`, `--execute`, and
fail-closed direct L3 TUN routing (`--netns-tun tun0` /
`KMSCUA_SKYDIVE_TUN` — verified 4/4 inside `caisson` / `cage-l3d` v2
namespaces, currently closed-source, with zero inner `mihomo` and zero
`tun2socks`). See [docs/skydive-linux.md](docs/skydive-linux.md) and
[docs/field-notes-skydive.md](docs/field-notes-skydive.md).

```sh
# One-shot local simulator
cua skydive --synthetic 'Describe the moving shape'

# Idle-standby resident daemon (0 FPS until `send`, auto-standby after 180 s idle)
cua skydive serve --synthetic --idle-ttl 180 &
cua skydive send 'Describe the square'
cua skydive send 'Now focus on the top-left corner'   # reuses the warm session
cua skydive status --json
cua skydive stop                                      # returns to 0-FPS standby
cua skydive shutdown
```

---

## 3. Install & Layout

### System Install

```sh
# Core (cuad + cua)
packaging/install.sh

# Include live planner/decider (Go 1.22+) and Skydive WebRTC:
KMSCUA_LIVE=1 KMSCUA_SKYDIVE=1 packaging/install.sh

cua doctor                          # verify daemon, build stamps, and tools
```

Public CLI/daemon entry points install to `/usr/local/bin/`; internal helpers
install cleanly to `/usr/local/libexec/kmscua/` (overridable via
`KMSCUA_LIBEXEC_DIR`, with sibling fallback for in-tree `target/release/`
builds):

| Location | Binaries |
|---|---|
| `/usr/local/bin/` | `cua`, `cuad` |
| `/usr/local/libexec/kmscua/` | `cua-planner`, `cua-skydive`, `kmscua-overlay` |

`cua --version` and `cuad --version` include git hash (`-dirty` when modified),
build time, profile, and target; `cua doctor` warns if the running daemon is
from a different build (`systemctl restart cuad`).

Requirements: a DRM card with an active CRTC and kernel `uinput` for `cuad`;
`wl-clipboard` or `xclip` for Wayland clipboard fallback; `ffmpeg` for contact
sheets/frame extraction; GStreamer H.264 encoder for recording (or
`--features cuad/jetson` on L4T); `sway` + `grim` + `wtype` + `dbus-daemon`
for `private-desktop`; `Xvfb` for `xcua`; Go 1.22+ for `worker/`.

### Repository Map

```text
crates/proto     wire protocol + blocking client (u32 length-prefixed JSON + binary payload)
crates/stream    DMA-BUF transport and unprivileged EGL render client
crates/cuad      root KMS/uinput daemon (capture, input, keymap, recorder, jetson/)
crates/xcua      standalone X11/Xvfb/XTEST backend + CLI + MCP server
crates/cua       client binary `cua` + library `kmscua_mcp`
  src/backend.rs         shared Backend trait (cuad Client, PrivateDesktop, XBackend)
  src/private_desktop.rs first-class Backend for private-desktop/start Sway sessions
  src/libexec.rs         helper resolver (KMSCUA_LIBEXEC_DIR -> sibling -> libexec)
  src/mcp.rs             MCP stdio server (rmcp), coordinate mapping, wait/record extras
  src/live.rs            autonomous vision-action loop (--execute, --decider, --watch)
  src/live/config.rs     providers.toml loader, provider/model resolver, `cua providers`
  src/live/luma.rs       L0 64×36 Rec.601 luma dirty-grid
  src/live/decide.rs     standalone `cua decide` CLI
  src/live/worker.rs     Go cua-planner JSONL bridge (plan + decide)
  src/live/control.rs    shared interactive stdin & physical seat0 takeover controller
  src/live/overlay.rs    shared GNOME Shell overlay client
  src/live/skydive.rs    Skydive WebRTC controller (one-shot + shared session loop)
  src/live/skydive/daemon.rs idle-standby resident daemon and JSONL UDS control client
worker/          Go VLM planner (OpenAI/Anthropic/Gemini) + L1 decision engines
skydive/         optional single-binary Rust WebRTC helper and Cage L3 check-tunnel.sh
overlay/         GNOME Shell 51 controls, drawing canvas, and D-Bus bridge
private-desktop/ rootless headless Sway launcher, demo GTK app, and smoke tests
packaging/       systemd units (`cuad.service`, `kmscua-skydive.service`), install.sh, virtual KMS
docs/            architecture, prior art, vendor tool shapes, and field notes
```

### Limitations

* **Pixels first on KMS**: `cuad` captures the scanout and injects on the seat
  without window scoping; `get_focused` reads AT-SPI (or Sway IPC under
  `--private`) best-effort.
* **Multi-monitor layout**: `cua layout` currently queries GNOME Mutter;
  rotated outputs are refused. (`xcua` reads RandR directly; `--private` is a
  single headless output.)
* **Trust boundary**: `cuad`'s socket group controls seat0 including lock/greeter
  screens. Use `--private <DIR>` or `xcua` whenever you want isolation.
* **Recording**: video-only (no audio), requires GStreamer H.264 (or Jetson
  VIC/NVENC) and `ffmpeg` on the client; not supported on `--private`.

### Roadmap & License

See [TODO.md](TODO.md). The Codex accessibility-tree MCP profile is specified
in [docs/vendor-tool-shapes.md](docs/vendor-tool-shapes.md) and intentionally
deferred until models trained on Linux AT-SPI trees exist.

MIT License. `third_party/libdrmtap` is MIT (Mariano Abad, see
`LICENSE.libdrmtap`); `worker/` incorporates Apache-2.0 planner components from
Dive Makeup (see `worker/NOTICE.md`).
