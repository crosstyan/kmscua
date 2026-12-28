---
name: kmscua
description: Inspect and operate Linux desktops through kmscua (`cua` and `cuad`), locally or over SSH. Use for physical KMS seats, virtual KMS (`cuad-virtual`), private headless Sway (`private-desktop`), isolated Xvfb (`cua --x11`), Jetson Orin, and deployment checks.
---

# kmscua

Pick the host and seat first. Run `cua backends` to see all 4 backends, their maintenance tier (Tier 1 vs Tier 2), and unified `--backend` specs (legacy `--socket`, `--private`, `--private-lazy`, and `--x11` remain supported aliases). Commands run on the host driving the display under the graphical user's account. **CLI `cua` is inspection/capture only** (`backends`, `doctor`, `status`, `displays`, `layout`, `screenshot`, `cursor`, `wake`, `focused`); all pointer, keyboard, and pen input runs through **`cua mcp`**.

## Routes

| Target | Tier | Route & isolation |
| --- | --- | --- |
| **1. Physical desktop (`seat0`)** | **Tier 1** | `env -u KMSCUA_PRIVATE cua --backend kms <cmd>` (or `kms:<socket>` / `--socket /run/kmscua/cuad.sock`). Shared cursor/keyboard/focus with the human — act only on the requested app. Over SSH, export `WAYLAND_DISPLAY=wayland-0` so `wl-copy` Unicode paste works. |
| **2. Private headless Sway** | **Tier 1** | **Lazy on-demand MCP** (single self-contained `cua` binary, zero Python/`grim` runtime, 1 thread / 0 sockets / 0 children while idle, spawns on first tool call, tears down on EOF or `SIGKILL` of `cua`): `cua --backend sway:lazy [--size WxH] [--xwayland] [--tablet] [--memory-max 4G [--memory-swap-max 0]] mcp` (alias `--private-lazy`; call MCP `doctor` first to start the session and read `run_argv_prefix` + `control_argv_prefix` on a healthy start, or take an initial `screenshot` for the quoted `<cua> private run <dir> -- PROGRAM` shell hint). **Attach**: `cua --backend sway:DIR doctor\|mcp` (alias `--private DIR`). **Eager MCP**: `cua private start DIR ... --mcp /usr/local/bin/cua`. **Launch shell apps safely**: `cua private run DIR -- PROGRAM [ARG...]` (clean private `HOME`/runtime/bus, local exec in your cwd). |
| **3. Virtual KMS (`seat-kmscua`)** | **Tier 2** | Unset `KMSCUA_PRIVATE DISPLAY XAUTHORITY WAYLAND_SOCKET SWAYSOCK`; export `WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0` and use `cua --backend virtual <cmd>` (or `virtual:<socket>` / `KMSCUA_SOCKET=/run/kmscua-virtual/cuad/cuad.sock`). Primary use: LAN-streamable off-screen DRM via `kmscast-lan`. Verify `seat-kmscua` / `Virtual-1`. `SessionPolicy` isolates `cua` from `seat0` GNOME D-Bus/handedness/AT-SPI, **not** shared-`$HOME` apps (see Chrome rule below). |
| **4. Isolated Xvfb (`x11`)** | **Tier 2** | Run both app and `cua --backend x11 mcp` (or `x11::N` / `--x11 env`) inside the same `env -u WAYLAND_DISPLAY -u XDG_SESSION_TYPE -u WAYLAND_SOCKET -u KMSCUA_PRIVATE -u KMSCUA_SOCKET -u SWAYSOCK xvfb-run -a -s "-screen 0 1280x720x24 -noreset" ...` invocation. |

### Browser isolation rule (shared-`$HOME` routes 3 & 4)

`private-desktop` already gives guests a fresh `HOME` and D-Bus. On `cuad-virtual` and `--x11`, launching Chrome without a fresh `--user-data-dir` forwards tabs to `seat0` via `SingletonSocket` (and on Wayland hosts, `xvfb-run` leaves `WAYLAND_DISPLAY` set so Chrome ignores `DISPLAY`; over SSH, `XDG_SESSION_TYPE=tty` crashes Wayland auto-detect). Always fail closed if `mktemp -d` fails, use an absolute packaged browser binary, and wrap in `dbus-run-session --`:

```sh
# Route 2 (cuad-virtual Weston); on bare Route 4 (inside the same xvfb-run shell),
# use --ozone-platform=x11 --window-position=0,0 --window-size=1280,720
profile=$(umask 077 && mktemp -d /tmp/kmscua-browser.XXXXXXXXXX) || exit 1
[ -n "$profile" ] || exit 1
[ -d "$profile" ] || exit 1
env -u CHROME_USER_DATA_DIR dbus-run-session -- /usr/bin/google-chrome-stable \
  --ozone-platform=wayland --user-data-dir="$profile" \
  --no-first-run --no-default-browser-check --start-maximized about:blank </dev/null >&2 &
browser=$!
# On teardown, stop "$browser", capture `ps_rc=0; ps_out=$(ps -eww -o args=) || ps_rc=$?`, run literal `grep_rc=0; printf '%s\n' "$ps_out" | grep -Fq -- "--user-data-dir=$profile" || grep_rc=$?`,
# and `rm -rf -- "$profile"` ONLY when `! kill -0 "$browser" 2>/dev/null && [ "$ps_rc" -eq 0 ] && [ "$grep_rc" -eq 1 ]` (else retain and print "$profile").
```

## Observe, act, verify (`cua mcp`)

1. **Preflight**: On `--backend sway:lazy` (`--private-lazy`), do **not** run bare CLI `cua doctor` or `cua displays` (which would query the ambient host socket); instead call **MCP `doctor`** first to materialize the lazy session and read `private_dir` + `run_argv_prefix` (then optionally run `cua --backend "sway:$private_dir" displays`). On all other routes, run CLI `cua --backend <spec> doctor` and `displays`; check `backend`, `tier`, `client_build` vs `daemon.build_id`, active display, and `can_paste_unicode`. On `cuad` routes, if `layout_rev` is `0` or displays are blanked, preserve the exact backend selector and run `cua --backend <spec> wake` (e.g. `cua --backend kms wake` or `cua --backend virtual wake` — never bare `cua wake`, which opens physical `seat0`; `x11` always reports `layout_rev: 0` and does not support `wake`). After physical monitor changes, run `cua --backend kms layout`.
2. **Establish coordinates**: Call MCP `screenshot` first (all clicks/drags/scrolls use coordinates from the latest full screenshot and are protected by `Request::Guarded` against `layout_rev` changes and pinned socket identity). If `private-desktop` has 0 windows, `screenshot` appends an empty-screen hint. If `cuad`'s socket is replaced mid-session, a one-shot notice invalidates prior coordinates — take a fresh `screenshot` before sending input; if an attached `private-desktop` is replaced, reconnect MCP to the intended session.
3. **Inspect & sequence**: Use `zoom` for small targets (keeps full-image coordinates), `get_focused` before typing, `computer_batch` for ordered multi-step gestures, and `wait_for_change` / `wait_for_stable` instead of blind sleeps. Stop on unexpected prompts, lock screens, or focus mismatch.
4. **Verify**: Recheck the affected region or app state/IPC after acting; never blindly repeat an ambiguous click.

## Remote SSH helper

Keep SSH stdio 100% clean (no shell banners, no `~/.ssh/config` `RemoteCommand`/TTY hijacking) so PNG stdout and `cua mcp` JSON-RPC stay intact:

```sh
physical_cua() {
  ssh -T -o RemoteCommand=none -o RequestTTY=no -S none cross-orin \
    env -u KMSCUA_PRIVATE WAYLAND_DISPLAY=wayland-0 \
    /usr/local/bin/cua --backend kms "$@"
}
physical_cua doctor
shot=$(mktemp --suffix=.png)
physical_cua screenshot --region 0,0,1024,96 --out /dev/stdout > "$shot"
# For MCP over SSH: physical_cua mcp
```

## Upgrades, verification, streaming & Linux sandbox notes

- **Verification**: `cargo test --workspace --all-features --locked`, `cargo test --locked -p cua --no-default-features`, `python3 packaging/test_install.py`, `python3 private-desktop/chrome_probe.py --self-test`, and `KMSCUA_TEST_CUA=target/debug/cua ./private-desktop/smoke`.
- **Upgrades**: Compare `cua doctor` `client_build` and `daemon.build_id` (versions alone can match across commits). Inspect `systemctl cat cuad.service cuad-virtual.service`; keep `--device /dev/dri/by-path/...` pinned on physical `cuad.service` when `vkms` is loaded so `card0` ordering never swaps seats. Restart `cuad` after replacing its binary and re-check `doctor`.
- **Read-only LAN viewers (`kmscast-lan`)**: Run the viewer under a **dedicated Unix account/UID distinct from `--owner` (`KMSCUA_OWNER`)** and grant access with `--stream-only-user VIEWER_USER` (`KMSCUA_STREAM_ONLY_USER=VIEWER_USER`). `SO_PEERCRED` restricts that distinct UID to read/stream operations (`Ping`, `Status`, `Displays`, `Cursor`, `Stream`); when `stream_only_uid` equals `control_uid`, the control owner retains input access (covered by `cargo test --locked -p cuad stream_only_peer_acl`; on deployment confirm `id -u VIEWER_USER` differs from the owner UID and a non-mutating denied call on the target socket such as `sudo -u VIEWER_USER cua --socket /run/kmscua/cuad.sock screenshot -o /dev/null` fails with `restricted to read/stream operations`).
- **Ubuntu 24.04+/26.04 AppArmor `userns`**: If sandboxed Chrome/Electron fails with `No usable sandbox!`, inspect kernel audit denials for that packaged binary and add a package-scoped AppArmor profile granting `userns` — never disable AppArmor globally (`apparmor_restrict_unprivileged_userns=0`) or pass `--no-sandbox`.
