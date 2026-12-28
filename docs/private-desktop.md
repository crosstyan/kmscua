# Private Wayland desktop

**Maintenance tier:** Tier 1 ([all backends](backends.md)) · [Start and register](../README.md#private-sway) · [Host runtime](../crates/desktop/src/private_host/mod.rs) · [Client](../crates/desktop/src/private_desktop.rs)

| Resource | Scope |
|---|---|
| `cua --backend sway:lazy [--size WxH] [--xwayland] [--tablet] [--memory-max SIZE [--memory-swap-max SIZE]] mcp` (alias `--private-lazy`) | On-demand MCP owner (`backend: "sway:lazy"`, `tier: 1`): single-threaded with zero additional processes, sockets or temp dirs during `initialize`/`tools/list`; self-launches `cua private start --lazy-session --exit-on-stdin-eof` on the first recognized `tools/call` (healthy MCP `doctor` returns `private_dir`, `run_argv_prefix` and `control_argv_prefix`), tears down on disconnect or `SIGKILL` of `cua`. Isolates inside a delegated `systemd-run --user --scope` unit (uncapped `memory.max=max` by default when started inside `user@<uid>.service`); unscoped fallback fails teardown nonzero if post-start same-UID `/proc/<pid>/environ` inspection is denied. Requires Linux `pidfd_open`/`pidfd_send_signal`; launch, cleanup, unexpected exit, or replaced-socket failures are sticky for that MCP connection (reconnect MCP to start a new session) |
| `packaging/install.sh [--private-only [--prefix /ABS/PREFIX]] [--with-tablet]` | Pure POSIX `sh` installer: stages and atomically installs the single `cua` binary at `<prefix>/bin/cua` (plus optional `<prefix>/lib/kmscua/tablet.so` with `--with-tablet`, overridable via `KMSCUA_TABLET_SO`; custom `--prefix` is for unprivileged `--private-only` installs) |
| `--backend sway:DIR` (aliases `--private DIR`, `KMSCUA_PRIVATE`) | Attach `cua` (`backend: "sway"`, `tier: 1`) to an already-running headless Sway output, 1280×720 by default. Requires an owned directory with mode 0700 and no symlinks (`<=107` byte socket paths) |
| `cua private start DIR --mcp /ABS/CUA` | Eager stdio MCP owner (checkout shim: `private-desktop/start`): locks `DIR`, binds pinned sockets, supervises `cua --private DIR mcp`, routes helper output to stderr, and tears down on stdin EOF or signal |
| `--memory-max SIZE [--memory-swap-max SIZE]` | Optional transient `systemd-run --user --scope` cgroup v2 cap (e.g. `4G` / `0`), verified via `memory.max` before launch (uncapped lazy sessions inside `user@<uid>.service` use an uncapped delegated scope for process tracking without raising `oom_score_adj`); `cua private run` joins via `SO_PEERCRED`-verified leaf |
| `DIR/control.sock` | Capture, input, read-only metadata (`info`, `app-env`, `windows`, `focus`, `screencopy`, `frame`), and stateful lazy launch registration (`register-run` in lazy sessions only). Held `O_PATH` pins reject replaced sockets |
| Capture & PNG | In-process `zwlr_screencopy_manager_v1` into region-sized `wl_shm` (zero `grim` binary). Explicit `screenshot` appends an empty-screen hint (with exact POSIX-quoted `<cua> private run <dir> -- PROGRAM` in `sway:lazy` mode) when `windows` reports `0` |
| `DIR/preview.sock` | Read-only cursor-on PNG frames encoded in-process. Anyone with access can see the app |
| `HOME`, `XDG_RUNTIME_DIR`, session bus | Temporary and `flock`-locked (`XDG_RUNTIME_DIR` in `$XDG_RUNTIME_DIR/cua-*` or `/tmp/cua-rt-*`; `HOME` in `/tmp/cua-home-*` to avoid `/run/user/<uid>` tmpfs pressure). Save outside `HOME` before quitting |
| Working directory, Unix account, files and network | Shared. Proxy variables omitted. Use a separate account, container or VM for untrusted apps |
| `cua private run DIR -- PROGRAM [ARG...]` | Validate `DIR/control.sock`, fetch read-only `app-env` v1, join active delegated scope if set (raising `oom_score_adj` only when memory-capped), and `exec` locally in the caller's working directory with sanitized guest environment (`cua private control DIR run -- ...` and checkout shim `private-desktop/control` delegate here too) |
| `--xwayland` | Private Xwayland (`xdotool` required upfront in lazy mode for X11 keyboard input; Wayland uses `wtype`) |
| `private-desktop/.deps/usr` | Optional checkout-only local `bin` and `lib` search paths (canonical target must resolve to a directory not writable by group or others and free of `:`, `;`, `$`, or control bytes) |

## Paint on a private tablet

Requires a C compiler, pkg-config, Wayland server headers and wlroots-0.20 matching Sway. Rebuild after wlroots changes. The helper loads only inside private Sway with `--tablet` (`KMSCUA_TABLET_SO` -> `<prefix>/lib/kmscua/tablet.so` -> checkout `private-desktop/.deps/tablet.so`).

```sh
private-desktop/build-tablet
KMSCUA_TEST_CUA=target/release/cua ./private-desktop/smoke --tablet
KMSCUA_TEST_CUA=target/release/cua ./private-desktop/smoke --tablet --xwayland
```

With PyQt6 installed both runs also check pressure, tilt, release and eraser events from MCP in a [Qt canvas](../private-desktop/tablet_probe.py). GTK 4 on Xwayland reported clicks without stylus axes in the same setup.

### Rebelle on GNOME

Quit any existing Rebelle instance first. `HOME="$HOME"` shares registration, preferences and recovery files with the host. Omit it for a temporary profile.

```sh
session=$(mktemp -d)
private-desktop/start "$session" --size 1536x864 --tablet --xwayland -- \
    env HOME="$HOME" QT_QPA_PLATFORM=xcb rebelle8 &
studio=$!
private-desktop/control "$session" wait
private-desktop/view "$session" --monitor HDMI-A-1 --fps 5 &
cua --backend "sway:$session" doctor
codex mcp add studio -- "$PWD/target/release/cua" --backend "sway:$session" mcp
```

| Check | Expected |
|---|---|
| `doctor` | `can_pen: true` |
| `screenshot` | Visible canvas. Use these coordinates even when the viewer scales the image |
| [`pen_stroke`](../README.md#actions) | Pressure and tilt. Private input rejects modifier keys on pen strokes |
| Viewer | GTK 4.6+, PyGObject. Omit `--monitor` for a window. 1–15 fps. Closing the viewer leaves Sway running |
| App exit or `kill -TERM "$studio"` | Launcher removes both sockets and temporary profile. [Remove MCP registration](../README.md#private-sway) |

## Socket protocol

| Socket | Request | Response |
|---|---|---|
| `control.sock` | JSON array of strings, then `shutdown(SHUT_WR)` (exception: `["register-run","<id>"]\n` keeps writing open to read `?<nonce>\n`, echoes `<nonce>\n`, then `shutdown(SHUT_WR)`) | `+` and payload or `-` and UTF-8 error, then EOF |
| `preview.sock` | Connect | One PNG with cursor, then EOF |

[Control & Host](../crates/desktop/src/private_host/mod.rs) · [Dispatch](../crates/desktop/src/private_host/server.rs) · [Tablet packets](../crates/desktop/src/private_host/tablet.rs)

```sh
cua private control "$session" info
cua private control "$session" app-env
cua private control "$session" windows
cua private control "$session" focus
cua private control "$session" frame > screen.png
cua private run "$session" -- private-desktop/demo &
```

`["guard","5","key","Return"]` requires Sway container 5 to have focus. Ordinary CLI and MCP actions target the seat directly. A full disconnect during a stroke cancels it and lifts the pen.

## Opt-in browser pipe smoke

`private-desktop/smoke --chrome` runs [`chrome_probe.py`](../private-desktop/chrome_probe.py) inside a fresh private Sway desktop using Chromium's zero-port `--remote-debugging-pipe` (FDs 3/4, fresh `--user-data-dir`, sandbox enabled), verifying two `requestAnimationFrame` ticks and a real private-desktop click (`event.isTrusted === true`).
