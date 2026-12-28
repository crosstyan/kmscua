# Daemon clients

| Component | Owns | Requires |
|---|---|---|
| [`cuad`](../crates/cuad/src/server.rs) | DRM devices, layout revision, cursor, uinput, seat activity | Device access |
| [`kmscua`](../crates/kms/src/lib.rs) | Requests, replies, [frame leases](../crates/kms/src/stream.rs) | Unix socket |
| [`kmscua-desktop`](../crates/desktop/src/backend.rs) | Session layout, keyboard, accessibility, private Sway, X11 | Selected backend |
| [`cua`](../crates/cua/src/mcp.rs) | Desktop selection, tools, image coordinates | MCP over stdio |

## External client

```toml
[dependencies]
kmscua = { path = "../kmscua/crates/kms" }
```

| Operation | Client API |
|---|---|
| Connect | `Client::from_env()` reads `KMSCUA_SOCKET`, default `/run/kmscua/cuad.sock`; `client.with_expected_socket(pin)` pins `(dev, ino)` |
| Geometry | `client.status()?` (includes `layout_rev` and `seat`) |
| Single image | `client.call(&Request::Screenshot { … })?` → PNG or JPEG |
| Guarded input | `client.call(&Request::Guarded { layout_rev, action })?`, `Request::InputIdle`, `Request::ReleaseAll` |
| Cancellable call | `client.call_cancellable(&req, &cancel)?` via `CancelHandle` |
| Human activity | `client.activity_watch()?` → dedicated connection |
| Recorder or video source | `client.stream(fps)?` → primary scanout only |

## DMA-BUF

```sh
cargo run --locked -p kmscua --example frames
```

[Metadata-only consumer](../crates/kms/examples/frames.rs)

| Step | Contract |
|---|---|
| Grant | Socket access plus either least-privilege `cuad --stream-only-user VIEWER_USER` (`KMSCUA_STREAM_ONLY_USER=VIEWER_USER`, using a **dedicated viewer UID distinct from `--owner` / `KMSCUA_OWNER`** so `SO_PEERCRED` restricts that UID to `Ping`, `Status`, `Displays`, `Cursor` and `Stream`; if `stream_only_uid == control_uid`, the control owner retains input access — verify with `cargo test --locked -p cuad stream_only_peer_acl` and confirm a non-mutating denied call on the target socket such as `sudo -u VIEWER_USER cua --socket /run/kmscua/cuad.sock screenshot -o /dev/null` fails with `restricted to read/stream operations`) or full `cuad --stream-user USER` (`KMSCUA_STREAM_USER=USER`). Disabled by default. Trust this UID with the full primary buffer, including other windows |
| Start | Up to four independent clients, 1–60 fps each. First successful export completes the handshake |
| Receive | `let frame = stream.next_frame()?;` One fresh `SCM_RIGHTS` descriptor per frame, even for a reused framebuffer ID |
| Inspect | `frame.header` carries sequence, capture time in µs since daemon start, layout revision, region, render node, fourcc, modifier, planes, offsets and pitches |
| Import | `frame.as_fd()` from `std::os::fd::AsFd`. Check geometry, revision and format before import. The compositor can reuse scanout storage |
| Finish | Complete reads or wait for hardware fences, then `frame.ack()?`. Dropping an unfinished frame closes the stream. ACK controls pacing, it cannot freeze a display buffer |
| Wire | Little-endian u32 size, ≤4096 bytes JSON, one descriptor. One-byte ACK carries the next requested fps. No pixel payload |

| Path | Pixel storage |
|---|---|
| Hardware consumer | Import the borrowed DMA-BUF directly when supported |
| Linear SDR | Enable `kmscua/linear`, call `frame.with_linear(|p| …)?`. Read `p.data` in rows of `p.stride` bytes. The view starts at the plane offset. Check `p.format` for packed 8-bit or 10-bit RGB and channel order |
| Other formats | On `Ok(None)` use [`libdrmtap::RenderContext::convert`](../crates/libdrmtap/src/split.rs) with reusable CPU storage or skip the frame. Geometry and synchronization errors propagate |
| MCP | PNG or JPEG response, then base64 for MCP |
| Xvfb | MIT-SHM, in-place channel conversion and cursor |
| Private Sway | Scoped Wayland screencopy into a shared memory file; shell (`frame`) and viewer (`preview.sock`) encode PNG in-process via `cua` |
