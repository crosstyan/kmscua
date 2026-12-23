# Separate human and agent focus on Sway

Sway can keep two cursors and two keyboard targets on one visible desktop.
The [optional seat config](../packaging/sway/kmscua-seat.conf) gives the
`cuad` pointer, keyboard and tablet to a logical seat named `kmscua`.
Other devices stay on the default `seat0`. Both seats can see and interact
with the same windows. For separate desktops, see
[private Wayland with a tablet](private-desktop.md#paint-on-a-private-tablet)
or [virtual KMS](virtual-desktop.md).

For a browser alongside Rebelle, prefer a **native Wayland browser** on
`seat0` and Rebelle via Xwayland on `kmscua`. Two programs using the same
Xwayland server can receive each other's keystrokes even when Sway reports
distinct focused windows. Use a private desktop when both apps need X11.

## Enable

Use a physical Sway session with the regular `cuad` service and its default
device names. Leave `--seat` and `KMSCUA_SEAT` unset. The
[Weston udev rule](../packaging/virtual/72-kmscua-virtual.rules) routes
`kmscua@seat-kmscua …` devices to a different physical seat, outside this
Sway session. No logind or udev changes are needed here.

1. Pause agent input. From a terminal in Sway, run `swaymsg -t get_inputs`.
   Check the three identifiers against the config. Sway uses decimal
   vendor and product numbers and replaces spaces with underscores. For a
   custom build, copy the file and substitute the exact identifiers.
2. Check existing Sway seat rules, including files loaded by `include`.
   Remove `seat seat0 attach *`, `seat * attach *` and any other explicit
   attachment of these devices to another seat. Sway can deliver an
   explicitly attached device to multiple seats. The config uses
   `seat seat0 fallback true` to collect only unassigned devices.
3. Add the following line to the Sway config, using an absolute path to
   your checkout or local copy.

   ```sway
   include /path/to/kmscua/packaging/sway/kmscua-seat.conf
   ```

4. Reload and check routing from the repo root. The checker needs Python 3
   and `swaymsg`. It reads [Sway IPC](https://github.com/swaywm/sway/blob/1.12/sway/sway-ipc.7.scd)
   without sending input.

   ```sh
   swaymsg reload
   packaging/sway/check-kmscua-seat
   ```

   The checker exits nonzero if a required device is missing, duplicated,
   assigned to the wrong seat or reported with the wrong type. It also
   rejects other devices on `kmscua` and an empty `seat0`. Inspect
   `swaymsg -t get_seats` and `cua status` on failure. An empty `pen_device`
   means the daemon has no tablet.

5. Start the client with the agent seat selected for Wayland keyboard
   layout lookup. Sway's attachment rules do the actual input routing.

   ```sh
   KMSCUA_WAYLAND_SEAT=kmscua cua mcp
   ```

[Sway's seat rules](https://github.com/swaywm/sway/blob/1.12/sway/sway-input.5.scd)
apply again when devices reconnect, including when `cuad` recreates its
pointer and pen after a layout change. Check routing again after service
restarts, device changes or config reloads. The checker reports a snapshot.
To revert, stop agent input, remove the include, restore prior seat rules,
reload Sway and unset `KMSCUA_WAYLAND_SEAT`.

## Check focus before typing

Try two visible native Wayland windows with disposable text first. Click one
with the human pointer and the other via the agent. Run
`packaging/sway/check-kmscua-seat` again. Its focus numbers should now be
different and match the intended nodes in `swaymsg -t get_tree`. New windows,
popups or workspace changes can redirect focus. A focus value of zero can
mean a surface outside the container tree has focus.

- Test tablet pressure and keyboard events in the target app before
  working on a real document. Verify where test text actually lands.
- Leave both the agent pointer and tablet mapped across the entire desktop.
  Avoid `map_to_output` on either device, including through wildcard or
  device-type rules. `cuad` already converts both sets of coordinates into
  desktop space. Mapping to one output again scales them twice.
- Screen capture, window management and compositor shortcuts remain shared.
  Accessibility focus, clipboard tools and the hardware cursor plane may
  reflect a different seat. Prefer explicit coordinates and inspect the
  result before continuing.
- Set `SWAYSOCK` to the physical Sway compositor's socket in the client
  environment. `cua layout --dry-run` reads logical rectangles with
  `swaymsg -rt get_outputs`. The output at `(0, 0)` sets the desktop scale,
  with connector name as the tiebreaker and fallback. Rotated and flipped
  outputs are unsupported. If `SWAYSOCK` is unset, the client queries GNOME
  Mutter. A stale socket causes Sway lookup to fail.
- `cua mcp` pushes the layout at startup. After rearranging displays, run
  `cua layout`, compare `cua status` with the expected placement and take a
  fresh screenshot. `switch_display` selects a crop and does not confine a seat.
- The physical input monitors in `cua live` and Skydive still react to human
  activity on the same physical seat.

## Verification

These tests used headless Sway 1.12 with simulated wlroots devices.
Physical multiseat hardware remains untested.

| Human window | Agent window | Result |
|---|---|---|
| GTK 4 native Wayland | Qt 5 native Wayland | Separate keyboard targets and working tablet input |
| GTK 4 native Wayland | Qt 5 XCB on Xwayland 24.1.15 | Separate keyboard targets and working tablet input |
| XCB on Xwayland | XCB on the same Xwayland server | Human keystrokes reached the wrong window despite distinct Sway focus IDs |

Both GTK/Qt combinations delivered a pressure ramp from 0.2 to 1 to 0,
tilt changes and eraser events to the agent app.

The device routing test substituted the synthetic devices' `0:0` vendor and
product numbers. Two native Wayland terminals kept distinct focus IDs across
device removal and reconnection. The checker detected missing devices, a
wildcard attachment to both seats and a human mouse attached to the agent
seat.

In a separate two-output session, `cua layout --dry-run` matched Sway's
logical coordinates for a 1920×1080 screen and a 3840×2160 screen at 1.5×
scale placed at `(-2560, -200)`.
