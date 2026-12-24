# Capture measurements

## MCP round trips, 2026-12-24

Linux x86-64, release builds, [GTK fixture](../private-desktop/demo), 1536×864. One persistent stdio client per version. Alternate the request order, discard two warmups, time 25 calls per action. Median of three runs in milliseconds, including JSON and base64.

| Backend | Action | `06c17be` median / p90 | `118eb15` median / p90 |
|---|---|---:|---:|
| Sway | Screenshot | 34.94 / 52.78 | 6.62 / 22.62 |
| Sway | Screenshot, `max_side=864` | 36.93 / 57.48 | 8.60 / 21.16 |
| Sway | Zoom | 30.78 / 45.68 | 1.50 / 16.62 |
| Sway | Focus | 7.21 / 7.94 | 1.28 / 2.25 |
| Xvfb | Screenshot | 7.23 / 11.28 | 3.03 / 7.03 |
| Xvfb | Screenshot, `max_side=864` | 10.19 / 13.07 | 6.16 / 7.43 |
| Xvfb | Zoom | 1.02 / 1.07 | 0.79 / 0.86 |
| Xvfb | Focus | 1.01 / 1.10 | 0.33 / 0.35 |

| Control | Details |
|---|---|
| Zoom | `[10,20,210,160]` after the scaled screenshot |
| Sway | Separate private sessions. The new capture includes the cursor. The decoded images differed only in the cursor area |
| Xvfb | Shared X server, 24-bit depth. Decoded pixels matched. Full screenshot medians ranged from 3.38–10.10 ms before and 1.99–5.12 ms after |
| Resource lifetime | 102 scaled screenshots per backend. Steady descriptor counts of 9 (Sway) and 10 (Xvfb). No private frame mappings between requests |

## DMA-BUF handoff

Synthetic Linux `udmabuf`, XR24, one plane, tight pitch. [Metadata client](../crates/kms/examples/frames.rs) and [kernel test](../crates/kms/src/stream/tests.rs).

| Input | Pixel bytes | Header including length | Descriptor | ACK |
|---|---:|---:|---:|---:|
| 3840×2160 | 33,177,600 | 285 B | 1 | 1 B |
| 7680×4320 | 132,710,400 | 285 B | 1 | 1 B |

Header size varies with metadata. These runs used no render-node path. Physical GPU and encoder costs depend on the buffer layout and import path.

## Jetson Orin, 2026-09-22

Ubuntu 22.04, GNOME Shell 42.9, Wayland.

| Path | Result |
|---|---|
| Shell screenshot D-Bus | Access denied |
| Screenshot portal | Cancelled without a foreground window |
| RemoteDesktop and ScreenCast portals | New prompt per process |
| Private Mutter D-Bus | 3840×2160 via PipeWire with input |
| [AT-SPI](../crates/desktop/src/atspi.rs) | GTK, Qt and VTE focus. Missing canvas content and window-relative coordinates |
| [libdrmtap](https://github.com/fxd0h/libdrmtap) and uinput | KMS capture through the lock screen and greeter |

Tegra needed an aarch64 build, an out-of-tree `uinput.ko` and the [EGL cursor fallback](../patches/libdrmtap-cursor-egl-fallback.patch) for nvmap buffers.

### 4K image processing

Single thread unless indicated.

| Step | Time |
|---|---|
| [`image`](https://github.com/image-rs/image) `resize` Triangle 4K→1080p | 134 ms |
| `image` `resize` Nearest | 84 ms |
| hand-written 2x2 box filter | 22 ms, ~5 ms across 12 cores |
| [`fast_image_resize`](https://github.com/Cykooz/fast_image_resize) Box (NEON) | 27 ms, 10.5 ms with `rayon` |
| `fast_image_resize` Bilinear 4K→1568 | 33 ms, 13 ms with `rayon` |
| `image` / [`png`](https://github.com/image-rs/image-png) Fast+Sub, 1080p | 9-11 ms, 1.1 MB |
| `png` Default+Adaptive | 280 ms, 0.8 MB |
| [`zune-png`](https://github.com/etemesi254/zune-image) default | 16 ms, 8 MB (no compression) |
| `image` JPEG q85 | 36 ms + 5 ms RGB conversion |
| [`jpeg-encoder`](https://github.com/vstroebel/jpeg-encoder) q85 from RGBA | 27 ms |

[Current pixel pipeline](../crates/pixels/src/lib.rs) · [Vendor tool shapes](vendor-tool-shapes.md)

## Design references

[Absolute pointer](https://github.com/agent-sh/computer-use-linux) · [Split DRM capture](https://github.com/rustdesk/rustdesk/discussions/15417) · [GNOME](https://github.com/tristanmuzzu/deskwright) · [KWin](https://github.com/isac322/kwin-mcp) · [Linux computer use discussion](https://github.com/openai/codex/issues/42846)
