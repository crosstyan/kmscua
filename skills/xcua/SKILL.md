---
name: xcua
description: Run an X11 GUI on an unprivileged Xvfb display through xcua MCP.
---

# xcua

```sh
xcua up --size 1280x720
state=${XCUA_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/xcua}
( . "$state/env" && unset WAYLAND_DISPLAY && xterm ) &
xcua doctor
```

| Task | Action |
|---|---|
| Connect | `xcua mcp` in the same state directory |
| Window management | `xcua up --wm auto` |
| Start a GUI | Source `env` in a subshell. Force X11 for clients that prefer Wayland |
| Target a window | `screenshot` → `click` → `get_focused` |
| Display restarted | Relaunch apps, refresh screenshot and check focus before retrying input |
| Stop | Save work before `xcua down`. Only stop displays you own |

`--display env` explicitly targets the shell's display. Keep it unset for an isolated desktop.
