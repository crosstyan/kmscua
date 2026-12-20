# TODO

Ordered by value. Completed milestones are kept briefly for context.

## Live planner & Skydive

- [x] Replace conservative byte-exact JPEG equality check with L0 64×36 Rec.601
  luma dirty-grid (`crates/cua/src/live/luma.rs`) so blinking carets and clocks
  do not abort execution, and record `submitted_screen_unchanged` instead of
  bailing.
- [x] Integrate native Google Gemini VLM planner (`--provider gemini`) and GA
  multimodal L1 Decision Models (`--decider gemini|openai`, `cua decide`,
  `--watch`, premature-done verification).
- [x] Promote `private-desktop` (headless Sway) to a first-class
  `kmscua_mcp::Backend` (`--private <DIR>` / `KMSCUA_PRIVATE`) across CLI, MCP,
  `cua live`, `cua decide`, and `cua skydive`.
- [x] Package internal helpers cleanly under `/usr/local/libexec/kmscua/` via
  `libexec::resolve_helper`.
- [x] Direct fail-closed Cage L3 TUN WebRTC routing in native single-binary
  Rust `cua-skydive` (`--netns-tun tun0`, `skydive/check-tunnel.sh` without
  temporary Mihomo, Pion, or SSH exit).
- [x] Idle-standby resident `cua skydive serve` daemon with JSONL UDS control
  commands (`send`, `pause`, `resume`, `stop`, `status`, `shutdown`),
  `--idle-ttl` auto-standby, and unlimited `--seconds 0` / action sessions.
- [ ] Optional voice-to-text / PipeWire push-to-talk frontend feeding the
  `cua skydive serve` JSONL UDS socket (`{"op":"send","prompt":"..."}`).
- [ ] Preserve significant L0 dirty-grid transitions across long L2 inference
  gaps and evaluate how reliably the planner notices transient errors/toasts
  before the next action.
- [ ] Measure the primary DMA-BUF feed against JPEG snapshots on Jetson and
  desktop GPUs; add per-output selection and damage tracking.
- [ ] Evaluate [Waywire](https://github.com/joshuadavidthomas/waywire)
  `InputDelivery1` receipts for compositor-verified delivery on rootless
  Wayland sessions ([docs/live-session.md](docs/live-session.md)).

## Codex profile (app-scoped, accessibility-first) — about 2 days

Not started, on purpose: current vision models do not need the tree and are not
trained on it. The wire shapes are in
[docs/vendor-tool-shapes.md](docs/vendor-tool-shapes.md) section 3;
`crates/cua/src/atspi.rs` already has the connection, app/window listing,
cached tree walk, and focused-node search.

1. Tree snapshot with a node budget, `do_action`, `EditableText` set/insert,
   `Text` selection, `Component` extents (window-relative on Wayland).
2. Text renderer for the Codex tree grammar with diff mode and `disableDiff`.
3. `cua mcp --profile codex` exposing `list_apps, get_app_state, click, drag,
   scroll, type_text, set_value, select_text, press_key,
   perform_secondary_action`.
4. Window geometry without a compositor API (`_NET_ACTIVE_WINDOW` via Xwayland
   fallback for focus).

## Claude Code parity — about half a day

- `request_access {apps, reason}` / `list_granted_applications` /
  `open_application`: app allowlist checked against focused AT-SPI application
  before mutating actions.
- `read_clipboard` / `write_clipboard` via `wl-paste`/`wl-copy`.

## Capture

- Layout readers beyond Mutter: KDE (`org.kde.KScreen` or `kscreen-doctor -j`),
  X11 (RandR).
- Layout without a compositor to ask (GDM greeter, lock screen on another seat):
  probe two ABS pointer positions per display via the hardware cursor plane.
- Rotated outputs: rotate the grabbed frame instead of refusing.
- Hotplug while recording: re-enumerate without waiting for recording to stop.
- Blanked output: detect an all-black frame and nudge (`Wake`) before retrying.
- `record_frames`: single-pass `ffmpeg` `select` filter instead of per-still
  seeks.
- Verify hotspot calibration on Tegra and teach older helpers to signal unknown
  hotspots separately from a real zero.

## Virtual desktop

- Cursor plane on `vkms`: read the cursor plane's shmem buffer so
  `cursor_position` works on the virtual desktop too.
- Xwayland: package a Weston build with Xwayland, or support another
  DRM-backend compositor (`sway`, `labwc`) in `kmscua-weston.sh`.
- Separate session bus for the virtual desktop so `get_focused` and clipboard
  target Weston's apps instead of seat0.
- Fold the second daemon into one `cuad` serving several DRM cards.

## Input

- Map named shortcuts through XKB where appropriate and check active-group
  reporting across GNOME, KWin, and wlroots.
- Touch/pen: a second `uinput` device with `BTN_TOUCH`.

## Privilege

- Package the libdrmtap helper split (`--helper`, `cap_sys_admin+ep` on a 0750
  binary owned by a dedicated group) so `cuad` can drop root; keep a udev rule
  for `/dev/uinput`.
- Tighten the systemd unit again once the Tegra device set is known
  (`DevicePolicy=closed` broke the EGL detile silently).

## Packaging

- Debian package with the systemd unit, group creation, and drop-in.
- `uinput.ko` DKMS recipe for L4T kernels.
- Run Rust and Go tests on `x86_64` and `aarch64` in CI, including a simulated
  display hotplug during a live task.

## oh-my-pi backend

- A `pi-natives` desktop backend that talks to `cuad`, so omp's own `computer`
  tool works on Wayland, lock screen included.
