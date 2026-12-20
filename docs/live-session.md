# Live Desktop Agent Architecture & Protocol

This document describes the architecture, protocols, and design trade-offs for
`cua live`, `cua decide`, and `cua skydive`. For historical Skydive bring-up
logs and measured experiments, see
[docs/field-notes-skydive.md](field-notes-skydive.md).

## Architecture Overview

Model inference runs out of process on hosted or local HTTP APIs. The Rust
controller owns capture, change detection, coordinate mapping, validation,
local controls, and desktop input. `cuad` (or `private-desktop`) never sees
model credentials, prompts, or network sockets.

```text
  Physical seat                      Rootless private desktop
  cuad (KMS + uinput)                private-desktop (headless Sway + control.sock)
           │                                        │
           └───────────────────┬────────────────────┘
                               ▼
  Controls / Takeover ──► cua live / decide (Rust) ──► GNOME overlay (optional)
                               │                ▲
       L0 64×36 luma grid,     │                │ PlanDecision (action / crop /
       JPEG, focus, history    ▼                │ observe / done) or DecideReply
                      cua-planner (Go worker, libexec)
                               │
                               └──► Vision Planner (OpenAI / Gemini / Anthropic)
                               └──► L1 Decision Engine (Gemini / OpenAI)
```

* **Desktop backends (`kmscua_mcp::Backend`)**: `cuad` (physical KMS + uinput)
  and `PrivateDesktop` (`--private <DIR>` headless Sway over `control.sock`)
  implement the same `Backend` trait. `cua live`, `cua decide`, CLI verbs, and
  `cua mcp` work across both without duplicating coordinate or input logic.
* **Rust controller (`crates/cua/src/live.rs`, `live/`)**: selects one display,
  private desktop, or static image; runs L0 change detection (`live/luma.rs`);
  collects best-effort focus text (AT-SPI or Sway `focus`); validates every
  proposed coordinate and key against the exact frame shown to the planner;
  dispatches actions directly when `--execute` is enabled; manages shared
  local controls (`live/control.rs`) and optional GNOME Shell annotations
  (`live/overlay.rs`).
* **Go worker (`worker/`, installed to `libexec/kmscua/cua-planner`)**: one
  child process per session over stdin/stdout JSONL with a cleared environment
  (only explicit proxy vars and the single resolved `KMSCUA_API_KEY` /
  `KMSCUA_DECISION_API_KEY` from `crates/cua/src/live/config.rs` via
  `~/.config/kmscua/providers.toml`, `--config`/`KMSCUA_CONFIG`, or standard
  provider env vars `GEMINI_API_KEY`/`GOOGLE_AI_API_KEY`, `OPENAI_API_KEY`,
  `ANTHROPIC_API_KEY`). Immediately unsets key env vars on startup and zeroes
  key byte slices on shutdown. Inspect active roles and key status without
  printing secrets via `cua providers [--json]`; see
  [docs/providers.example.toml](providers.example.toml).

## Helper Resolution (`libexec`)

Internal binaries (`cua-planner`, `cua-skydive`, `kmscua-overlay`) live outside
`/usr/local/bin`. Rust resolves them via
[`crates/cua/src/libexec.rs`](../crates/cua/src/libexec.rs) in order:

1. `$KMSCUA_LIBEXEC_DIR/<name>`
2. Sibling of `std::env::current_exe()` (for in-tree `target/release` runs)
3. `/usr/local/libexec/kmscua/<name>`
4. `/usr/libexec/kmscua/<name>`

## Three-Tier Perception & Control (`cua live` & `cua decide`)

### L0 — Local 64×36 Rec.601 Luma Dirty-Grid (`live/luma.rs`)

Instead of comparing raw JPEG bytes (which false-triggers on blinking carets,
clocks, and encoder noise), `cua live` downsamples each frame into a 64×36
mean-luminance grid (Rec.601 weights `77R + 150G + 29B >> 8`) and diffs cell
deltas against `DEFAULT_THRESHOLD = 12`, merging contiguous changed cells into
bounding `dirty_rects`:

* **Post-action settling**: after dispatching an action, polls up to 6×150 ms
  and breaks early once a change has appeared and consecutive polls differ by
  at most 1 cell.
* **Non-fatal quiet screens**: if 0 cells change after 6 polls, the controller
  does *not* abort. It appends `outcome: "submitted_screen_unchanged"` to the
  planner's `history` (adding a stall hint after 2 consecutive unchanged steps)
  so the agent can re-aim, focus, or scroll.
* **`--watch` pre-filter**: after an initial L1 check, `--watch <CONDITION>`
  skips L1 API calls while 0 cells change, avoiding redundant network cost.

### L1 — Multimodal Decision Models (`cua decide` & `--decider`)

`cua-planner` multiplexes structured zero-output-token decision calls over the
same JSONL pipe using `"kind": "decide"`:

* **Providers**: `--decider gemini` (`POST /v1beta/decisions`, default model
  `gemini-decision-2`, mapping `predicate` ↔ `noul`) and `--decider openai`
  (`POST /v1/decisions`, default model `gpt-6-luna`).
* **Question types**: `predicate` (probability in `[0, 1]` + confidence) and
  `choice` (2–32 discrete options with per-choice probability distribution).
* **Uses in `cua live`**:
  * `--watch <CONDITION>`: polls via L0 + L1 predicate `condition_met` until
    `probability >= 0.70`, then exits 0 (`--watch-only`) or starts the planner.
  * Completion verification: when `--execute` and `--decider` are active and
    the planner claims `done: true`, `cua live` asks L1 `goal_completed` on a
    fresh full-screen frame. If `probability < 0.50`, it rejects the premature
    completion, logs `outcome: "done_rejected"` into `history`, and continues
    (capped at 2 overrides to prevent infinite loops).
* **Standalone CLI**: `cua decide` exposes the same L1 engines for shell
  scripts and orchestrators (`-q name=instructions`,
  `-c name:opt1,opt2=instructions`, `--image`, `--display`, `--no-image`,
  `--private`, `--json`).

### L2 — Vision-Language Planners (`worker/internal/classic/`)

Adapted from Dive Makeup's Classic planners (Apache-2.0; see
[`worker/NOTICE.md`](../worker/NOTICE.md)) plus a native Google Gemini VLM
planner:

* `--provider openai-compat` (default `https://api.openai.com/v1/chat/completions`)
* `--provider responses` (default `https://api.openai.com/v1/responses`,
  supports GPT-6.3 Astra `--stream --lookback 1..6` client-side `video_read`)
* `--provider anthropic` (default `https://api.anthropic.com/v1/messages`)
* `--provider gemini` (default `https://generativelanguage.googleapis.com/v1beta`,
  auto-resolving `:generateContent`, skipping `thought: true` parts, mapping
  `SAFETY` blocks to `refused`)

Each turn sends `{"kind":"plan", "id", "task_id", "prompt", "step", "history",
"jpeg", "clip"?, "focus"?}` and receives one validated `Decision` (`action`,
`inspect_roi`, `observe`, `clarify_question`, `done`, or `refused`).

## Physical Seat vs. Private Desktop Execution

| Property | Physical KMS (`--display <CONN>`) | Private Sway (`--private <DIR>`) |
|---|---|---|
| Capture | `cuad` JPEG snapshot or DMA-BUF `--stream` | `control.sock` `["frame"]` PNG → bounded decode |
| Focus context | Best-effort AT-SPI `get_focused` (non-blocking) | Best-effort Sway `["focus"]` JSON |
| Input dispatch | `Request::Guarded { layout_rev, action }` + seat0 active check | Direct `control.sock` input (no focused window required) |
| Human takeover | Optional `--takeover` (`cuad` `ActivityWatch` on seat0) | Isolated virtual seat (no physical input conflict) |
| Overlay | Optional `--overlay controls\|ink` (GNOME Shell) | N/A |
| Interactive steering | `--interactive` (`:pause`, `:resume [prompt]`, `:stop`, follow-up text) | Same |

## Direct Skydive WebRTC Protocol (`cua skydive`)

The optional `cua-skydive` helper (`skydive/src/main.rs`, using `opendyv`
crates in its own Cargo workspace) streams CPU-encoded H.264 Baseline Level 3.1
video and typed events over WebRTC.

1. **Controller ↔ helper pipe (`--managed`)**: a little-endian `u32` length
   prefixes the initial UTF-8 prompt. The helper requests frames with `F`; the
   controller replies `P` (paused), `V` (`u64` generation + fixed RGBA), or `T`
   (`u64` generation + follow-up text + RGBA). Inbound gestures (`A`) and
   drawings (`D`) carry `u64` generation + length-prefixed JSON (≤ 64 KiB) and
   expect a 1-byte `0`/`1` acknowledgement. Optional final `L` carries a label
   (≤ 4096 B) for `--notify`. Passing `--seconds 0` removes the fixed
   wall-clock timer for resident sessions.
2. **Idle-standby resident daemon (`crates/cua/src/live/skydive/daemon.rs`)**:
   `cua skydive serve` listens on a `0600` JSONL Unix socket
   (`$XDG_RUNTIME_DIR/kmscua/skydive.sock` / `KMSCUA_SKYDIVE_SOCK`) in 0-FPS
   `standby`. `send` wakes a warm `--managed --interactive --seconds 0`
   session (or injects a follow-up with zero WebRTC cold-start), while
   `pause`/`resume`/`stop`/`status`/`shutdown` control the lifecycle over
   single-line JSONL — a clean seam for GNOME shortcuts, launchers, or future
   voice-to-text / PipeWire push-to-talk. After `--idle-ttl` seconds of
   inactivity (default `180 s`), the daemon drops back to 0-FPS `standby`.
3. **Network transports (all fail-closed, zero host IP leaks)**:
   * **Loopback simulator** (default without `--connect`): local WebRTC peer,
     no credentials or network.
   * **Mixed proxy** (`KMSCUA_SKYDIVE_PROXY=127.0.0.1:PORT`): HTTPS CONNECT for
     signaling + SOCKS5 UDP ASSOCIATE for STUN and WebRTC media.
   * **Direct Cage L3 TUN** (`--netns-tun <IFACE>` / `KMSCUA_SKYDIVE_TUN`):
     validates sysfs TUN device type (`65534`), exclusive `default dev <IFACE>`
     IPv4 route, and per-candidate route pinning; binds UDP directly to the TUN
     IPv4 address and uses direct HTTPS (or `KMSCUA_SKYDIVE_PROXY` if set) with
     redirects disabled.

## Hardware-in-the-Loop Verification (2026-12-20)

* **Physical KMS / DRM + `uinput` + `nvh264enc` (`DP-1`, 2560×1440, `nvidia-drm`)**:
  * `/usr/local/bin/cua` resolved `/usr/local/libexec/kmscua/cua-planner`;
    `cua record` captured 133 frames (`8.9 s`, `0` dropped, `nvh264enc`) with
    a valid 6-tile contact sheet.
  * `cua decide --display DP-1` verified a live GTK4 `private-desktop/demo`
    window with both `--provider gemini` (`3.73 s`, `p = 0.996`) and
    `--provider openai` (`2.93 s`, `p = 1.0`).
  * Autonomous `cua live --display DP-1 --execute --provider gemini --model
    gemini-3.8-flash --decider gemini` ran with `stdin = /dev/null` and the
    physical AT-SPI bus unavailable (`Connection refused`), typed the note and
    pressed Enter via `uinput`, and passed L1 completion verification in
    `30.7 s` (post-run `cua decide` confirmed `saved` at `p = 0.996`).
* **Direct Cage L3 v2 TUN Skydive (`--netns-tun tun0`, native Rust `webrtc 0.21` / `rtc 0.21`, no inner proxy)**:
  * Unprivileged `cua-skydive --netns-tun tun0 --macos-compat --connect
    --check-connection` inside `caisson` / `cage-l3d` v2 (currently
    closed-source) namespaces passed **4/4** (`Session confirmed`, 0 unmatched
    datagrams) on both `ft` (`ft-egress`, MTU 1492, `4.65 s` & `4.45 s`) and
    `irv` (`egress`, MTU 1420, `5.90 s` & `4.42 s`). See
    [docs/field-notes-skydive.md](field-notes-skydive.md).

## Remaining Future Directions

* **Dedicated session library & non-blocking `cuad` capture**: publish frames
  independently of recording and move blocking encode/write off the capture
  thread.
* **Verified compositor delivery receipts**: evaluate
  [Waywire](https://github.com/joshuadavidthomas/waywire) (`InputDelivery1`
  receipts) for rootless Wayland sessions where the compositor confirms which
  window received a click or drag.
* **Multi-frame transition retention**: retain significant L0 dirty-grid
  transitions across slow L2 inference calls so transient dialogs or toasts are
  not missed between turns.
