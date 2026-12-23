# kmscua

Linux computer use over stdio MCP. The host agent supplies the model.

## Choose a desktop

| Use case | MCP server | Input and focus | Cost and limits |
|---|---|---|---|
| Paint while someone uses GNOME | [`cua --private DIR mcp`](docs/private-desktop.md) | Headless Sway, independent pointer, keyboard, tablet, read-only viewer | CPU rendering, temporary home, optional Xwayland |
| Run an X11 app in CI | `xcua mcp` | Xvfb and XTEST, independent focus | No root, GPU, Wayland or pen. Optional window manager |
| Test the DRM and uinput path off seat0 | [`cuad` on vkms](docs/virtual-desktop.md) | Weston, virtual DRM card, udev seat | Root setup, kernel support, software rendering, host session bus |
| Operate an existing desktop | `cua mcp` | Physical scanout and the user's seat | Root daemon. Pointer, keyboard and focus shared across monitors |
| Share Sway windows with separate focus | [Sway seats](docs/multiseat.md) | Human and agent on different logical seats | Shared windows and pixels. Xwayland focus limitations |

**Access** — `cuad` socket access permits capture and input at the lock screen and greeter. `switch_display` crops the image. Keyboard input still goes to the focused window. Private displays share the Unix user's file and network access. Use a separate account or VM for untrusted apps.

## Build

```sh
cargo build --release --locked -p cua -p xcua
export PATH="$PWD/target/release:$PATH"
```

## MCP

### Private Sway

Requires Python 3.10+, Sway, grim, wtype and dbus-daemon. The demo and viewer use GTK 4 and PyGObject.

```sh
session=$(mktemp -d)
private-desktop/start "$session" --size 1280x720 -- private-desktop/demo &
studio=$!
private-desktop/control "$session" wait
codex mcp add studio -- "$PWD/target/release/cua" --private "$session" mcp
```

```sh
cua --private "$session" doctor
private-desktop/view "$session" --fps 5
```

After saving to a persistent path, quit the app or stop the launcher. The viewer can close independently.

```sh
codex mcp remove studio
kill -TERM "$studio"
wait "$studio" || test "$?" = 143
rmdir "$session"
```

[Private tablet, Xwayland, Rebelle and second monitor](docs/private-desktop.md#paint-on-a-private-tablet)

### Xvfb

Requires Xvfb. Replace `xterm` with the app to run.

```sh
export XCUA_STATE_DIR=$(mktemp -d)
xcua up --size 1280x720
codex mcp add x11 --env XCUA_STATE_DIR="$XCUA_STATE_DIR" -- "$PWD/target/release/xcua" mcp
( . "$XCUA_STATE_DIR/env" && unset WAYLAND_DISPLAY && xterm ) &
xcua doctor
```

| Command | Lifetime |
|---|---|
| `xcua mcp` alone | Auto-start, shared by clients in the same state directory, stop on last clean disconnect |
| `xcua up` or `xcua up --wm auto` | Persistent until `xcua down` |
| `xcua --display :N mcp` | Explicit attachment. External server stays running |
| `xcua down` | Stops owned display and apps on it. For an attachment, forgets the display |

```sh
codex mcp remove x11
xcua down
```

### Physical KMS

Requires DRM with active scanout, `/dev/uinput`, systemd and sudo. The installer initializes the libdrmtap submodule, adds the selected user to `kmscua` and enables `cuad.service`. Restart an existing daemon after upgrade.

```sh
packaging/install.sh
sudo systemctl restart cuad
/usr/local/bin/cua doctor
/usr/local/bin/cua layout
codex mcp add kmscua -- /usr/local/bin/cua mcp
```

`cua layout` reads Mutter or Sway. MCP tries this on startup. Re-run after rearranging displays. For another harness, use the same executable and arguments after `--`.

## Actions

| Tool | Coordinates |
|---|---|
| `screenshot`, `switch_display` | Establish image pixels. A failed full capture invalidates them |
| `zoom` | `[x0,y0,x1,y1]` with exclusive end, keeps the full image coordinates |
| `wait_for_change`, `wait_for_stable` | Optional `[x,y,width,height]` |
| `scroll` | Signed wheel ticks, positive right and down |
| `pen_click`, `pen_stroke` | Tablet only. One stroke per pen lift. Pressure 0–1, tilt −64…63, duration in seconds |
| `cua` CLI | Native desktop pixels, independent of MCP scaling |

`computer_batch` stops at the first failure. Example for a focused editor after `screenshot`

```json
{"actions":[
  {"action":"click","x":240,"y":177},
  {"action":"type_text","text":"Sketch"},
  {"action":"press_key","key":"Return"},
  {"action":"screenshot"}
]}
```

`pen_stroke` on a visible canvas

```json
{"points":[[100,200,0.1],[180,140,0.9],[260,200,0.1]],"smooth":true,"duration":0.35,"settle":true}
```

## Changes

| Removed | Current path |
|---|---|
| `live`, `decide`, `providers`, Go worker | Harness + MCP |
| `--tools` profiles | One Sky-style schema on both servers |
| `xcua` input and batch subcommands | `xcua mcp` |
| Recording, replay, timeline tools, Jetson encoder | Screenshots and private preview only |

## Verification

```sh
git submodule update --init
cargo test --workspace --locked
cargo build --locked -p cua
KMSCUA_TEST_CUA=target/debug/cua private-desktop/smoke
```

[Optional Skydive](docs/skydive-linux.md) · [State transitions](docs/states.md) · [Tool comparisons](docs/vendor-tool-shapes.md) · [Capture measurements](docs/prior-art.md) · [MIT](LICENSE) · [libdrmtap](LICENSE.libdrmtap)
