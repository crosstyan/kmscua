---
name: kmscua
description: Inspect and operate Linux desktops through kmscua (`cua` and `cuad`), locally or over SSH. Use for physical KMS seats, virtual KMS (`cuad-virtual`), private headless Sway (`private-desktop`), isolated Xvfb (`cua --x11`), Jetson Orin, and deployment checks.
---

# kmscua

Pick the host and seat first. Commands run on the host driving the display under the graphical user's account. **CLI `cua` is inspection/capture only** (`doctor`, `status`, `displays`, `layout`, `screenshot`, `cursor`, `wake`, `focused`); all pointer, keyboard, and pen input runs through **`cua mcp`**.

## Routes

| Target | Route & isolation |
| --- | --- |
| **1. Physical desktop (`seat0`)** | `env -u KMSCUA_PRIVATE cua --socket /run/kmscua/cuad.sock <cmd>`. Shared cursor/keyboard/focus with the human — act only on the requested app. Over SSH, export `WAYLAND_DISPLAY=wayland-0` so `wl-copy` Unicode paste works. |
| **2. Virtual KMS (`seat-kmscua`)** | Unset `KMSCUA_PRIVATE DISPLAY XAUTHORITY WAYLAND_SOCKET SWAYSOCK`; export `KMSCUA_SOCKET=/run/kmscua-virtual/cuad/cuad.sock` and `WAYLAND_DISPLAY=/run/kmscua-virtual/wayland/wayland-0`. Verify `seat-kmscua` / `Virtual-1`. `SessionPolicy` isolates `cua` from `seat0` GNOME D-Bus/handedness/AT-SPI, **not** shared-`$HOME` apps (see Chrome rule below). |
| **3. Private headless Sway** | **Attach**: `cua --private DIR doctor\|mcp` (manual desktops outlive MCP). **Ephemeral MCP** (auto-teardown on stdin EOF/signal): `private-desktop/start DIR [--size WxH] [--tablet] [--xwayland] [--memory-max 4G [--memory-swap-max 0]] --mcp /usr/local/bin/cua`. **Launch shell apps safely**: `private-desktop/control DIR wait` then `private-desktop/control DIR run -- PROGRAM [ARG...]` (clean private `HOME`/runtime/bus, local exec in your cwd). |
| **4. Isolated Xvfb (`--x11`)** | Run both app and `cua --x11 env mcp` (or `--x11 :N`) inside `env -u WAYLAND_DISPLAY -u XDG_SESSION_TYPE -u KMSCUA_PRIVATE -u KMSCUA_SOCKET -u SWAYSOCK xvfb-run -a -s "-screen 0 1280x720x24" ...`. |

### Browser isolation rule (shared-`$HOME` routes 2 & 4)

`private-desktop` already gives guests a fresh `HOME` and D-Bus. On `cuad-virtual` and `--x11`, launching Chrome without a fresh `--user-data-dir` forwards tabs to `seat0` via `SingletonSocket` (and on Wayland hosts, `xvfb-run` leaves `WAYLAND_DISPLAY` set so Chrome ignores `DISPLAY`; over SSH, `XDG_SESSION_TYPE=tty` crashes Wayland auto-detect). Always create a `0700` temp profile and pass the explicit Ozone platform + `dbus-run-session`:

```sh
# Route 2 (cuad-virtual Weston); on bare Route 4 (Xvfb), use
# --ozone-platform=x11 --window-position=0,0 --window-size=1280,720
profile=$(umask 077 && mktemp -d)
env -u CHROME_USER_DATA_DIR dbus-run-session -- google-chrome-stable \
  --ozone-platform=wayland --user-data-dir="$profile" \
  --no-first-run --no-default-browser-check --start-maximized about:blank
# Remove "$profile" only after the browser process tree has exited.
```

## Observe, act, verify (`cua mcp`)

1. **Preflight**: Run `cua doctor` and `cua displays` on the chosen route. Check `client_build` vs `daemon.build_id`, active display, `layout_rev`, and `can_paste_unicode`. If `layout_rev` is `0` or displays are blanked, run `cua wake`. After physical monitor changes, run `cua layout`.
2. **Establish coordinates**: Call MCP `screenshot` first (all clicks/drags/scrolls use coordinates from the latest full screenshot and are protected by `Request::Guarded` against `layout_rev` changes and pinned socket identity). If `private-desktop` has 0 windows, `screenshot` appends an empty-screen hint; if `cuad` or the private socket is replaced mid-session, a one-shot restart notice invalidates prior coordinates — take a fresh `screenshot` before sending input.
3. **Inspect & sequence**: Use `zoom` for small targets (keeps full-image coordinates), `get_focused` before typing, `computer_batch` for ordered multi-step gestures, and `wait_for_change` / `wait_for_stable` instead of blind sleeps. Stop on unexpected prompts, lock screens, or focus mismatch.
4. **Verify**: Recheck the affected region or app state/IPC after acting; never blindly repeat an ambiguous click.

## Remote SSH helper

Keep SSH stdio 100% clean (no shell banners, no `~/.ssh/config` `RemoteCommand`/TTY hijacking) so PNG stdout and `cua mcp` JSON-RPC stay intact:

```sh
physical_cua() {
  ssh -T -o RemoteCommand=none -o RequestTTY=no -S none cross-orin \
    env -u KMSCUA_PRIVATE WAYLAND_DISPLAY=wayland-0 \
    /usr/local/bin/cua --socket /run/kmscua/cuad.sock "$@"
}
physical_cua doctor
shot=$(mktemp --suffix=.png)
physical_cua screenshot --region 0,0,1024,96 --out /dev/stdout > "$shot"
# For MCP over SSH: physical_cua mcp
```

## Upgrades, streaming & Linux sandbox notes

- **Upgrades**: Compare `cua doctor` `client_build` and `daemon.build_id` (versions alone can match across commits). Inspect `systemctl cat cuad.service cuad-virtual.service`; keep `--device /dev/dri/by-path/...` pinned on physical `cuad.service` when `vkms` is loaded so `card0` ordering never swaps seats. Restart `cuad` after replacing its binary and re-check `doctor`.
- **Read-only LAN viewers (`kmscast-lan`)**: Grant access with `--stream-only-user` (`KMSCUA_STREAM_ONLY_USER`) so viewers can only stream frames/cursor and never inject input.
- **Ubuntu 24.04+/26.04 AppArmor `userns`**: If sandboxed Chrome/Electron fails with `No usable sandbox!`, inspect kernel audit denials for that packaged binary and add a package-scoped AppArmor profile granting `userns` — never disable AppArmor globally (`apparmor_restrict_unprivileged_userns=0`) or pass `--no-sandbox`.
