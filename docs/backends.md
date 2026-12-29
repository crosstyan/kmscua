# Backends and maintenance tiers

Run `cua backends` to inspect the supported desktop backends and unified `--backend` specs without contacting any daemon.

```sh
cua backends
```

## Unified `--backend` interface

Every desktop backend implements the same `kmscua_desktop::Backend` trait (carrying `BackendInfo { id, offscreen, lazy }`) and reports an additive `"backend"` field in `cua doctor` / MCP `doctor` JSON. Maintenance tiers below are a documentation/support policy and are not shown in CLI or `doctor` output.

| Backend | Tier | Off-screen | Lazy | `--backend` spec | Legacy alias | Default target |
| --- | --- | --- | --- | --- | --- | --- |
| **Physical KMS** | **Tier 1** | no | no | `--backend kms` / `kms:<socket>` | `--socket <socket>` / `KMSCUA_SOCKET` | `/run/kmscua/cuad.sock` |
| **Headless Sway (lazy)** | **Tier 1** | yes | yes | `--backend sway:lazy` (`mcp` only) | `--private-lazy` | On-demand owned session |
| **Headless Sway (attach)** | **Tier 1** | yes | no | `--backend sway:<dir>` | `--private <dir>` / `KMSCUA_PRIVATE` | Caller-owned `0700` dir |
| **Virtual KMS (`vkms`)** | **Tier 2** | yes | no | `--backend virtual` / `virtual:<socket>` | `KMSCUA_SOCKET=/run/kmscua-virtual/cuad/cuad.sock` | `/run/kmscua-virtual/cuad/cuad.sock` |
| **X11 / Xvfb** | **Tier 2** | yes | no | `--backend x11` / `x11:<display>` | `--x11 env` / `--x11 :N` | `$DISPLAY` |

Legacy flags (`--socket`, `--private`, `--private-lazy`, `--x11`) remain supported as 100% backwards-compatible aliases. Lazy session options (`--size`, `--xwayland`, `--tablet`, `--memory-max`, `--memory-swap-max`) work identically with `--backend sway:lazy` and `--private-lazy`.

## Maintenance tier policy

### Tier 1 — Primary (full CI, live smoke, active feature work)

- **`kms`** ([Physical KMS](../README.md#physical-kms)): Primary host desktop automation over `cuad` + `libdrmtap` + `/dev/uinput`. Supports multi-monitor `cua layout`, `cua wake`, hardware/pointer/stylus input, and `SO_PEERCRED` stream-only LAN viewers (`kmscast-lan`).
- **`sway` / `sway:lazy`** ([Private Wayland desktop](private-desktop.md)): Primary off-screen isolated desktop. Zero-idle single-binary MCP ownership (`cua --backend sway:lazy mcp`, zero Python/grim runtime), optional Xwayland, wlroots pressure/tilt tablet, delegated cgroup v2 memory caps, read-only GTK viewer, and `cua private run DIR -- PROGRAM`.

### Tier 2 — Supported secondary (kept minimal, regression-tested)

- **`virtual`** ([Virtual KMS](virtual-desktop.md)): Off-seat0 `vkms` + Weston + `cuad-virtual` for DRM/uinput verification and LAN-streamable virtual desktops via `kmscast-lan`. Automatically isolated from ambient `seat0` GNOME D-Bus/AT-SPI by `SessionPolicy`.
- **`x11`** ([Xvfb](../README.md#xvfb)): Minimal X11/Xvfb fallback using MIT-SHM 1.2 + XTEST for CI environments without DRM or Wayland. Optional Cargo feature (`--no-default-features` omits `x11` and rejects `--backend x11` with a clear error).

## Quick examples

```sh
# Tier 1: Zero-idle headless Sway MCP server
codex mcp add studio -- /usr/local/bin/cua --backend sway:lazy mcp

# Tier 1: Physical seat0 inspection and MCP
cua --backend kms doctor
codex mcp add kmscua -- /usr/local/bin/cua --backend kms mcp

# Tier 2: Virtual KMS (cuad-virtual; pass Weston WAYLAND_DISPLAY and clear conflicting seat0 display vars)
env -u DISPLAY -u XAUTHORITY -u WAYLAND_SOCKET -u SWAYSOCK -u KMSCUA_PRIVATE -u KMSCUA_SOCKET \
  WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0 cua --backend virtual doctor
cua --backend virtual wake
codex mcp add virtual --env WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0 -- \
  env -u DISPLAY -u XAUTHORITY -u WAYLAND_SOCKET -u SWAYSOCK -u KMSCUA_PRIVATE -u KMSCUA_SOCKET \
  /usr/local/bin/cua --backend virtual mcp

# Tier 2: Isolated Xvfb session
xvfb-run -a -s '-screen 0 1280x720x24 -noreset' \
  sh -c 'xterm </dev/null >&2 & exec "$1" --backend x11 mcp' sh /usr/local/bin/cua
```
