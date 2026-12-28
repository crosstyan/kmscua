# kmscua

Linux computer use over stdio MCP. The host agent supplies the model.

[Backends and tiers](docs/backends.md) · [Daemon client API and DMA-BUF example](docs/clients.md) · [Desktop lifetimes](docs/states.md)

## Choose a desktop

Run `cua backends` to list all backends, maintenance tiers, and `--backend` specs (legacy `--socket`, `--private`, `--private-lazy`, and `--x11` flags remain supported aliases).

| Use case | Tier | MCP server | Input and focus | Cost and limits |
|---|---|---|---|---|
| Isolated desktop on demand (zero idle cost) | **Tier 1** | [`cua --backend sway:lazy mcp`](docs/private-desktop.md) | Headless Sway launched on first tool call, independent pointer, keyboard, optional tablet, read-only viewer | 0 additional processes/sockets while idle; CPU rendering, temporary home, optional Xwayland & cgroup memory cap |
| Paint or persist across MCP reconnects | **Tier 1** | [`cua --backend sway:DIR mcp`](docs/private-desktop.md) | Attach to a running headless Sway session | Manual lifetime (`cua private start DIR ...`) |
| Operate an existing desktop | **Tier 1** | `cua --backend kms mcp` | Physical scanout and the user's seat | Root daemon. Pointer, keyboard and focus shared across monitors |
| LAN-streamable virtual DRM (`kmscast-lan`) or DRM/uinput test off seat0 | **Tier 2** | [`cua --backend virtual mcp`](docs/virtual-desktop.md) | Weston, virtual DRM card (`vkms`), udev seat | Root setup, kernel support, software rendering, shared `$HOME` |
| Run an X11 app in CI | **Tier 2** | `cua --backend x11 mcp` | Xvfb and XTEST, independent focus | No root, GPU, Wayland or pen. Optional window manager |
| Share Sway windows with separate focus | **Tier 1** | [Sway seats](docs/multiseat.md) | Human and agent on different logical seats | Shared windows and pixels. Xwayland focus limitations |

**Access** — `cuad` socket access permits capture and input at the lock screen and greeter. `switch_display` crops the image. Keyboard input still goes to the focused window. Private displays share the Unix user's file and network access. Use a separate account or VM for untrusted apps.

## Build

```sh
cargo build --release --locked -p cua
export PATH="$PWD/target/release:$PATH"
```

## MCP

### Private Sway

Requires Sway, `wtype` and `dbus-daemon` (plus `Xwayland` and `xdotool` for `--xwayland`). Zero Python runtime and zero `grim` dependency; PNG capture (`frame` and `preview.sock`) and the virtual pointer run in-process inside `cua`. The optional demo and read-only viewer use GTK 4 and PyGObject.

Install the single self-contained `cua` binary without touching `cuad` or systemd (or omit `--private-only` to install physical `cuad` too), then register `--backend sway:lazy` (or legacy alias `--private-lazy`):

```sh
packaging/install.sh --private-only
codex mcp add studio -- /usr/local/bin/cua --backend sway:lazy mcp
```

`initialize` and `tools/list` open zero sockets, spawn zero additional processes, and create zero directories (zero idle wakeups). The first recognized `tools/call` (such as `doctor` or `screenshot`) self-launches `cua private start --lazy-session --exit-on-stdin-eof`, bringing up an isolated headless Sway desktop and tearing everything down automatically when MCP disconnects (including `SIGKILL` of `cua`). A successful MCP `doctor` call returns `run_argv_prefix` (`["<cua>", "private", "run", "<dir>", "--"]`) and `control_argv_prefix` (`["<cua>", "private", "control", "<dir>"]`), and an explicit `screenshot` when no windows exist yet appends a POSIX-quoted `<cua> private run <dir> -- PROGRAM` shell hint. Optional flags before `mcp`: `--size WIDTHxHEIGHT`, `--xwayland`, `--tablet` (requires `install.sh --with-tablet`, `private-desktop/build-tablet`, or `KMSCUA_TABLET_SO=/abs/path/to/tablet.so`), and `--memory-max SIZE [--memory-swap-max SIZE]`.

For an eager MCP-owned desktop at a caller-chosen `0700` session directory, run `cua private start "$session" ... --mcp` (or the checkout shim `private-desktop/start`) and remove the empty directory after the client exits:

```sh
# Shell 1 — allocate a fresh 0700 session directory, print its path, and run a one-shot MCP client:
session=$(umask 077 && mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/cua-s.XXXXXXXX") || exit 1
[ -n "$session" ] || exit 1
[ -d "$session" ] || exit 1
printf 'session=%s\n' "$session" || exit 1
codex -c "mcp_servers.studio.command=\"$PWD/target/release/cua\"" \
  -c "mcp_servers.studio.args=[\"private\",\"start\",\"$session\",\"--size\",\"1280x720\",\"--mcp\",\"$PWD/target/release/cua\"]"
rmdir "$session"
```

```sh
# Shell 2 — assign the unique `session` path printed by Shell 1 and launch apps into it:
session=/run/user/1000/cua-s.XXXXXXXX
[ -n "$session" ] || exit 1
[ -d "$session" ] || exit 1
cua private control "$session" wait
cua private run "$session" -- private-desktop/demo &
```

For a manual desktop whose lifetime is independent of MCP reconnects:

```sh
session=$(umask 077 && mktemp -d)
cua private start "$session" --size 1280x720 -- private-desktop/demo &
studio=$!
cua private control "$session" wait
codex mcp add studio -- "$PWD/target/release/cua" --backend "sway:$session" mcp
```

```sh
cua --backend "sway:$session" doctor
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

Requires Xvfb with MIT-SHM 1.2 and XTEST, `xvfb-run` and `xauth`. The wrapper owns the server. Replace `xterm` with the app to run. Keep its output off MCP stdout. Clear Wayland and backend selector variables so toolkits and Chromium do not escape onto a live Wayland session.

```sh
codex mcp add x11 -- env -u WAYLAND_DISPLAY -u XDG_SESSION_TYPE -u SWAYSOCK -u KMSCUA_PRIVATE -u KMSCUA_SOCKET \
    xvfb-run -a -s '-screen 0 1280x720x24 -noreset' \
    sh -c 'xterm </dev/null >&2 & exec "$1" --backend x11 mcp' sh "$PWD/target/release/cua"
```

When running Chrome or Chromium under Xvfb while sharing an account with a personal session, allocate a fresh `0700` `--user-data-dir` inside the same `xvfb-run` shell as `cua --x11 env mcp`, fail closed if directory creation fails, clear `CHROME_USER_DATA_DIR` and Wayland variables, wrap the browser in `dbus-run-session --`, and force `--ozone-platform=x11`:

```sh
codex mcp add x11-browser -- env -u WAYLAND_DISPLAY -u XDG_SESSION_TYPE -u WAYLAND_SOCKET \
    -u SWAYSOCK -u KMSCUA_PRIVATE -u KMSCUA_SOCKET -u CHROME_USER_DATA_DIR \
    xvfb-run -a -s '-screen 0 1280x720x24 -noreset' \
    sh -ceu '
      profile=$(umask 077 && mktemp -d /tmp/kmscua-browser.XXXXXXXXXX) || exit 1
      [ -n "$profile" ] || exit 1
      [ -d "$profile" ] || exit 1
      dbus-run-session -- /usr/bin/google-chrome-stable --ozone-platform=x11 \
        --user-data-dir="$profile" --no-first-run --no-default-browser-check \
        --window-position=0,0 --window-size=1280,720 about:blank </dev/null >&2 &
      browser=$!
      cleanup() {
        kill -TERM "$browser" 2>/dev/null || true
        wait "$browser" 2>/dev/null || true
        ps_rc=0
        ps_out=$(ps -eww -o args=) || ps_rc=$?
        grep_rc=0
        if [ "$ps_rc" -eq 0 ]; then
          printf "%s\n" "$ps_out" | grep -Fq -- "--user-data-dir=$profile" || grep_rc=$?
        fi
        if ! kill -0 "$browser" 2>/dev/null && [ "$ps_rc" -eq 0 ] && [ "$grep_rc" -eq 1 ]; then
          rm -rf -- "$profile"
        else
          printf "retaining browser profile (exit unconfirmed): %s\n" "$profile" >&2
        fi
      }
      trap cleanup EXIT
      "$1" --x11 env mcp
    ' sh "$PWD/target/release/cua"
```

| Target | Lifetime |
|---|---|
| `xvfb-run` | One display for the command. Stop the client after saving |
| `cua --backend x11 mcp` (`--x11 env`) | Use `DISPLAY` and `XAUTHORITY` from the launching shell |
| `cua --backend x11::N mcp` (`--x11 :N`) | Attach to an existing display. Relaunch after server loss or screen growth |
| `cua --backend kms mcp` (`cua mcp`) | Physical `cuad` on `/run/kmscua/cuad.sock` |

One little-endian 32-bit BGRX screen. The X server fills shared memory directly. Set up a window manager separately when needed.

### Physical KMS

Requires DRM with active scanout, `/dev/uinput`, systemd and sudo. The installer initializes the libdrmtap submodule, adds the selected user to `kmscua` and enables `cuad.service`. Restart an existing daemon after upgrade.

```sh
packaging/install.sh
sudo systemctl restart cuad
/usr/local/bin/cua backends
/usr/local/bin/cua --backend kms doctor
/usr/local/bin/cua --backend kms layout
codex mcp add kmscua -- /usr/local/bin/cua --backend kms mcp
```

Launch from the target session. Wayland, clipboard and accessibility use the caller’s display and bus variables. `cua layout` reads Mutter or Sway. MCP tries this on startup. Re-run after rearranging displays. For another harness, use the same executable and arguments after `--`.

## Actions

| Tool | Coordinates |
|---|---|
| `screenshot`, `switch_display` | Establish image pixels. A failed full capture invalidates them |
| `zoom` | `[x0,y0,x1,y1]` with exclusive end, keeps the full image coordinates |
| `wait_for_change`, `wait_for_stable` | Optional `[x,y,width,height]` |
| `scroll` | Signed wheel ticks, positive right and down |
| `pen_click`, `pen_stroke` | Tablet only. One stroke per pen lift. Pressure 0–1, tilt −64…63, duration in seconds |
| `cua screenshot --region x,y,w,h` | Native desktop pixels, independent of MCP scaling |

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
| `--tools` profiles | One Sky-style schema across backends |
| Native input subcommands | MCP actions or [typed daemon requests](docs/clients.md) |
| `xcua` and built-in Xvfb lifecycle | `cua --x11 env mcp` |
| Recording, replay, timeline tools, Jetson encoder | External clients can import [DMA-BUFs](docs/clients.md#dma-buf) |
| `cua skydive` and GNOME overlay | [KMSCast](https://github.com/crosstyan/kmscast) · `kmscast` and `kmscast-peer` |

## Verification

```sh
git submodule update --init
cargo test --workspace --all-features --locked
cargo test --locked -p cua --no-default-features
cargo build --locked -p cua
python3 packaging/test_install.py
python3 private-desktop/chrome_probe.py --self-test
KMSCUA_TEST_CUA=target/debug/cua ./private-desktop/smoke
KMSCUA_TEST_CUA=target/debug/cua ./private-desktop/smoke --chrome
```

[State transitions](docs/states.md) · [Tool comparisons](docs/vendor-tool-shapes.md) · [Capture measurements](docs/prior-art.md) · [MIT](LICENSE) · [libdrmtap](LICENSE.libdrmtap)
