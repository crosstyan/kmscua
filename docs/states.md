# State transitions

| Owner | Event | Transition |
|---|---|---|
| [MCP](../crates/cua/src/mcp.rs) | Connect, select display, refresh | Awaiting frame → ready only after valid capture. Failure leaves coordinates unavailable |
| [MCP](../crates/cua/src/mcp.rs) | Endpoint socket replacement (`O_PATH` pin) | Invalidate view → reset `SessionPolicy` and handedness → retire prior raw button hold without cross-daemon release → append one-shot turnover notice |
| [MCP](../crates/cua/src/mcp.rs) | Zoom or wait region | Read current view. Zoom preserves it. A full result replaces it |
| [Batch](../crates/cua/src/mcp/sky.rs) | Next action | Run in order under one tool dispatch lock. First error ends batch |
| [X11](../crates/desktop/src/x11.rs) | Attach | One explicit server and fixed MIT-SHM mapping per session. Connection loss is terminal |
| [XTEST](../crates/desktop/src/x11/input.rs) | Hold or disconnect | Record this client's presses. Failed actions unwind to their entry depth. Exit releases the remaining controls |
| [Private Sway](../private-desktop/start) | Launch | Lock owned 0700 directory → bind pinned sockets → wait for bus, compositor and `HEADLESS-1` → run guest, idle loop or `--mcp` stdio child → sweep marked orphans, reap groups and unlink matching pins |
| [Screencopy](../crates/desktop/src/screencopy.rs) | Private capture | Request region → check format, size and stride → submit size-sealed SHM → map only after ready. Timeout or failure drops the connection |
| [Tablet](../private-desktop/tablet.c) | In, down, up, out | Outside → hover → contact → hover → outside. Cancel or disconnect releases contact and exits proximity |
| [Physical pen](../crates/cuad/src/input/pen.rs) | Stroke | Validate → approach → tip down → samples → release, including error cleanup |
| [Control sockets](../crates/kms/src/listener.rs) | Start or stop | Recover a stale socket only after connection refusal. On shutdown unlink the original device and inode only |
| [KMS](../crates/cuad/src/server.rs) | Hotplug or layout update | Recompute geometry → advance revision. Unverified revision blocks guarded input and streaming |
| [Cursor](../crates/cuad/src/capture/hotspot.rs) | Stable motion | Candidate → confirmed after independent agreement for the same shape |
| [Activity monitor](../crates/cuad/src/server/activity.rs) | Arm seat0 | Idle → active → finished. Activity, device loss or monitor failure invalidates control |
| [DMA-BUF stream](../crates/kms/src/stream.rs) | Next frame | Per client, idle → borrowed frame → acknowledged. Abandonment or ten seconds without ACK disconnects that client |

## Resource lifetimes

| Owner | Invariant |
|---|---|
| [Linear DMA-BUF](../crates/kms/src/stream/linear.rs) | Validate the plane and backing size, wait for the write fence, map read-only. Bracket the borrowed view with `DMA_BUF_IOCTL_SYNC` read start and end. The guard ends access during unwinding |
| [DMA-BUF](../crates/libdrmtap/src/split.rs) | Clone the descriptor while the frame owns it. Conversion borrows the descriptor and pixel vector synchronously. Clear the output pointer on success and error before reallocation |
| [XKB](../crates/desktop/src/wayland_keymap.rs) | Keep source bytes alive during compilation. Each handle owns one reference. Mutate the keyboard state exclusively |

## Checks

| Optional test | Command |
|---|---|
| Read and write access to `/dev/udmabuf` | `cargo test --locked -p kmscua --features linear -- --ignored` |
| Wayland keyboard | `cargo test --locked -p kmscua-desktop --features wayland-keymap -- --ignored` |
| Headed Chrome/Chromium zero-port CDP pipe | `KMSCUA_TEST_CUA=target/debug/cua private-desktop/smoke --chrome` |

```sh
cargo test --locked --workspace --all-features
cargo build --locked -p cua
private-desktop/build-tablet
KMSCUA_TEST_CUA=target/debug/cua private-desktop/smoke --tablet --xwayland
```
