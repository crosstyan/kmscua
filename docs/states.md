# State transitions

| Owner | Event | Transition |
|---|---|---|
| [MCP](../crates/cua/src/mcp.rs) | Connect, select display, refresh | Awaiting frame → ready only after valid capture. Failure leaves coordinates unavailable |
| [MCP](../crates/cua/src/mcp.rs) | Zoom or wait region | Read current view. Zoom preserves it. A full result replaces it |
| [Batch](../crates/cua/src/mcp/sky.rs) | Next action | Run in order under one tool dispatch lock. First error ends batch |
| [Xvfb](../crates/xcua/src/xvfb.rs) | Probe | Gone, live or silent. Verify nonce or process identity before signalling |
| [Xvfb](../crates/xcua/src/xvfb.rs) | Start or adopt | Explicit attachment, persistent owner or MCP owner with registered users |
| [Xvfb](../crates/xcua/src/xvfb.rs) | Client exits | Drop registration. Last client releases MCP-owned Xvfb. Persistent and external displays survive |
| [X11](../crates/xcua/src/backend.rs) | Server replacement | Read retries once → reject next input → ready. Failed input reports restart immediately, never replayed |
| [Private Sway](../private-desktop/start) | Launch | Bind private sockets → wait for bus and compositor → launch app → serve → reap groups and remove runtime |
| [Tablet](../private-desktop/tablet.c) | In, down, up, out | Outside → hover → contact → hover → outside. Cancel or disconnect releases contact and exits proximity |
| [Physical pen](../crates/cuad/src/input/pen.rs) | Stroke | Validate → approach → tip down → samples → release, including error cleanup |
| [KMS](../crates/cuad/src/server.rs) | Hotplug or layout update | Recompute geometry → advance revision. Unverified revision blocks guarded input and streaming |
| [Cursor](../crates/cuad/src/capture/hotspot.rs) | Stable motion | Candidate → confirmed after independent agreement for the same shape |
| [Activity monitor](../crates/cuad/src/server/activity.rs) | Arm seat0 | Idle → active → finished. Activity, device loss or monitor failure invalidates control |
| [Skydive daemon](../crates/cua/src/skydive/daemon.rs) | Send, stop, idle expiry | Standby → starting → connected → stopping → standby. A late controller cannot revive a stopped session |
| [Local control](../crates/cua/src/skydive/control.rs) | Pause, resume, correction, stop | Running ↔ paused, stopped terminal. Each transition invalidates the previous generation |
| [Controller](../skydive/src/controller.rs) | Submit and acknowledge | Disarmed → awaiting matching prompt ID → armed. Pause or generation change disarms |
| [Video](../crates/cua/src/skydive.rs) | Instruction and frame | Disarmed → awaiting frame → fresh. Each attempt consumes one frame, age under one second |
| [Private focus](../crates/cua/src/skydive/private.rs) | Capture and execute | Empty → stable window → consumed. Only a move allows refreshing an implicit click on the same window |
| [Events](../skydive/src/events.rs) | Task finish | Interactive → task ended → disarm and continue. One-shot, transport failure or stop → closed |

## Resource lifetimes

| Owner | Invariant |
|---|---|
| [DMA-BUF](../crates/libdrmtap/src/split.rs) | Clone the descriptor while the frame owns it. Conversion borrows the descriptor and pixel vector synchronously. Clear the output pointer on success and error before reallocation |
| [XKB](../crates/cua/src/wayland_keymap.rs) | Keep source bytes alive during compilation. Each handle owns one reference. Mutate the keyboard state exclusively |
| [Daemon signals](../crates/cua/src/skydive/daemon.rs) | Handler only stores the shutdown flag atomically. The event loop drains the session |

## Checks

```sh
cargo test --locked --workspace --all-features
cargo test --locked --manifest-path skydive/Cargo.toml
cargo build --locked -p cua --features skydive
private-desktop/build-tablet
KMSCUA_TEST_CUA=target/debug/cua KMSCUA_TEST_SKYDIVE=target/debug/cua private-desktop/smoke --tablet --xwayland
```
