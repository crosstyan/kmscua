# Private Wayland desktop

[Start and register](../README.md#private-sway) · [Launcher](../private-desktop/start) · [Client](../crates/cua/src/private_desktop.rs)

| Resource | Scope |
|---|---|
| `--private DIR` or `KMSCUA_PRIVATE` | One headless Sway output, 1280×720 by default. Use an owned directory with mode 0700 |
| `DIR/control.sock` | Capture and input. Anyone with access can control the app |
| `DIR/preview.sock` | Read-only frames. Anyone with access can see the app |
| `HOME`, `XDG_RUNTIME_DIR`, session bus | Temporary. Save outside the temporary home before quitting |
| Working directory, Unix account, files and network | Shared. Proxy variables omitted. Use a separate account, container or VM for untrusted apps |
| `--xwayland` | Private Xwayland. X11 keys via `xdotool`, Wayland via `wtype` |
| `private-desktop/.deps/usr` | Optional local `bin` and `lib` search paths |

## Paint on a private tablet

Requires a C compiler, pkg-config, Wayland server headers and wlroots-0.20 matching Sway. Rebuild after wlroots changes. The helper loads only inside private Sway with `--tablet`.

```sh
private-desktop/build-tablet
KMSCUA_TEST_CUA=target/release/cua private-desktop/smoke --tablet --xwayland
```

### Rebelle on GNOME

Quit any existing Rebelle instance first. `HOME="$HOME"` shares registration, preferences and recovery files with the host. Omit it for a temporary profile.

```sh
session=$(mktemp -d)
private-desktop/start "$session" --size 1536x864 --tablet --xwayland -- \
    env HOME="$HOME" QT_QPA_PLATFORM=xcb rebelle8 &
studio=$!
private-desktop/control "$session" wait
private-desktop/view "$session" --monitor HDMI-A-1 --fps 5 &
cua --private "$session" doctor
codex mcp add studio -- "$PWD/target/release/cua" --private "$session" mcp
```

| Check | Expected |
|---|---|
| `doctor` | `can_pen: true` |
| `screenshot` | Visible canvas. Use these coordinates even when the viewer scales the image |
| [`pen_stroke`](../README.md#actions) | Pressure and tilt. Private input rejects modifier keys on pen strokes |
| Viewer | GTK 4.6+, PyGObject. Omit `--monitor` for a window. 1–15 fps. Closing the viewer leaves Sway running |
| App exit or `kill -TERM "$studio"` | Launcher removes both sockets and temporary profile. [Remove MCP registration](../README.md#private-sway) |

## Scanout Lab

```sh
private-desktop/smoke --calibrate
```

[Randomized GTK fixture](../private-desktop/calibrate) · [Skydive observations](field-notes-skydive.md#hosted-scanout-lab-2026-12-20)

## Socket protocol

| Socket | Request | Response |
|---|---|---|
| `control.sock` | JSON array of strings, then `shutdown(SHUT_WR)` | `+` and payload or `-` and UTF-8 error, then EOF |
| `preview.sock` | Connect | One PNG with cursor, then EOF |

[Control CLI](../private-desktop/control) · [Dispatch](../private-desktop/start) · [Tablet packets](../private-desktop/tablet.py)

```sh
private-desktop/control "$session" info
private-desktop/control "$session" focus
private-desktop/control "$session" frame > screen.png
```

`["guard","5","key","Return"]` requires Sway container 5 to have focus. Ordinary CLI and MCP actions target the seat directly. A full disconnect during a stroke cancels it and lifts the pen.
