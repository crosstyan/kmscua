# TODO

Ordered by value. Estimates are for one person who knows the codebase.

## Live planner

- The [exit-side checks](docs/live-session.md#isolating-the-platform-rejection)
  confirmed session creation with `macos` and a rejection with `linux`.
  Investigate intermittent DTLS stalls through the tunnel separately
  with a controlled WebRTC peer. Turn the temporary transport used for
  the [GNOME test](docs/live-session.md#gnome-browser-experiment) into
  an explicit, reproducible exit-side option with address verification.
- Preserve important visual transitions across inference gaps and evaluate
  how reliably the planner notices a transient error before the next action.
- [Session design](docs/live-session.md) covers local interruption
  on human activity, worker isolation and verified input delivery in Waywire.
- Measure the primary DMA-BUF feed against JPEG snapshots on Jetson and desktop
  GPUs. Add per-output selection and damage tracking.
- Improve the conservative JPEG equality check for animations and blinking
  carets. Distinguish action effects from unrelated changes.

## Codex profile (app-scoped, accessibility-first) — about 2 days

Not started, on purpose: current vision models do not need the tree and are not trained
on it (see the README's "Not yet"). Build it only for a model that is. The wire shapes
are in [docs/vendor-tool-shapes.md](docs/vendor-tool-shapes.md) section 3; nothing below
needs more research. `crates/cua/src/atspi.rs` already has the connection, the app and
window listing, the cached tree walk and the focused-node search.

1. Tree snapshot with a node budget, `do_action`, `EditableText` set/insert, `Text`
   selection, `Component` extents (window-relative on Wayland; scanout mapping needs the
   window origin, which needs the compositor). About half a day on top of `atspi.rs`.
   The MIT `atspi_tree.rs` in agent-sh/computer-use-linux is a good reference.
2. Text renderer for the Codex tree grammar (`<index> <role> (<states>) <title>, Value:…,
   Secondary Actions:…`, four-space indent, `The focused UI element is N …`), with the
   diff mode and `disableDiff`.
3. `cua mcp --profile codex` exposing `list_apps, get_app_state, click, drag, scroll,
   type_text, set_value, select_text, press_key, perform_secondary_action` with `app` on
   every call, `element_index` as a string, window-cropped screenshots, and a refreshed
   tree returned from every action.
4. Window geometry without a compositor API: AT-SPI window extents for the crop, and
   `_NET_ACTIVE_WINDOW` via Xwayland as a fallback for focus. Native-Wayland-only apps
   with no AT-SPI tree fall back to coordinates.

## Claude Code parity — about half a day

- `request_access {apps, reason}` / `list_granted_applications` / `open_application`:
  an allowlist of app names checked against the focused AT-SPI application before
  mutating actions, with the vendor error text. `atspi.rs` already knows the active app.
- `read_clipboard` / `write_clipboard` via `wl-paste`/`wl-copy` (already used for
  non-ASCII typing).

## Capture

- Layout readers beyond Mutter: KDE (`org.kde.KScreen` or `kscreen-doctor -j`), X11
  (RandR; under Xwayland it reports the layout at a uniform scale, which the daemon
  already tolerates). `cua layout` only speaks `org.gnome.Mutter.DisplayConfig`.
- Layout without a compositor to ask (GDM greeter, lock screen on another seat): probe
  it. Move the pointer to a few ABS points, read which CRTC's cursor plane is visible
  and where; two points per display fix its affine map. Needs the hardware cursor,
  moves the pointer briefly. Also a `doctor` check that the pushed layout agrees with
  the probe.
- Rotated outputs: the layout planner refuses them; rotate the grabbed frame instead.
- Hotplug while recording: the re-enumeration waits until the recording stops.
- Blanked output: detect an all-black frame and nudge (`Wake`) before retrying, instead
  of returning black.
- `record_frames` extracts each still with its own ffmpeg seek (about 0.3 s each);
  one pass with a `select` filter would make a 30-frame sheet several times faster.
- Verify hotspot calibration on Tegra and teach older helpers to signal
  unknown hotspots separately from a real zero.

## Virtual desktop

- Cursor plane on vkms: libdrmtap reports no cursor there; read the cursor plane's
  shmem buffer so `cursor_position` works on the virtual desktop too.
- Xwayland: package a weston build with the xwayland module, or support another
  DRM-backend compositor (sway, labwc) in `kmscua-weston.sh`.
- Separate session bus for the virtual desktop so `get_focused` and the clipboard
  target weston's apps, not the seat0 session.
- Fold the second daemon into one `cuad` serving several cards (one socket); the
  virtual desktop would then be one more display `switch_display` can pick.

## Input

- Map named shortcuts through XKB where appropriate and check active-group
  reporting across GNOME, KWin and wlroots.
- Touch/pen: a second uinput device with `BTN_TOUCH` for apps that only take touch.

## Privilege

- Package the libdrmtap helper split (`--helper`, `cap_sys_admin+ep` on a 0750 binary
  owned by a dedicated group) so `cuad` can drop root; keep a udev rule for
  `/dev/uinput`.
- Tighten the systemd unit again once the Tegra device set is known
  (`DevicePolicy=closed` broke the EGL detile silently).

## Packaging

- Debian package with the systemd unit, group creation and the drop-in.
- `uinput.ko` DKMS recipe for L4T kernels.
- Run Rust and Go tests on x86_64 and aarch64 in CI, including a simulated
  display hotplug during a live task.

## oh-my-pi backend

- A `pi-natives` desktop backend that talks to `cuad`, so omp's own `computer` tool
  works on Wayland, lock screen included. About a day.
