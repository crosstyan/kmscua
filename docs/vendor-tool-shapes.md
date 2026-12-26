# Computer-use interfaces

[Desktop actions](../README.md#actions) · [Schemas](../crates/cua/src/mcp/sky.rs) · [Contract tests](../crates/cua/src/mcp/sky/tests.rs)

## kmscua

| Intent | MCP | Target |
|---|---|---|
| Preflight | `doctor` | Check capture, input, handedness, seat scope and clipboard paste |
| Observe | `screenshot`, `switch_display` | Establish coordinates in the returned image |
| Inspect | `zoom`, `get_focused`, `cursor_position` | Preserve the current coordinate system |
| Point or click | `move {x, y}`, `click {x, y, mouse_button?, click_count?}` | Current desktop |
| Draw or hold | `drag {from_x, from_y, to_x, to_y}`, `left_mouse_down`, `left_mouse_up` | Mouse (`left_mouse_*` omitted on backends without holds) |
| Scroll | `scroll {x, y, scrollX?, scrollY?}` | Signed wheel ticks, positive right and down |
| Edit | `press_key {key}`, `hold_key {text, duration}`, `type_text {text}` | Focused application (`hold_key` omitted on backends without holds) |
| Paint | `pen_click`, [`pen_stroke`](../crates/cua/src/mcp/pen.rs) | Tablet pressure, tilt and eraser |
| Synchronize | `wait {duration}`, `wait_for_change`, `wait_for_stable` | Wait or sample pixels, then capture a full screenshot |
| Sequence | `computer_batch {actions}` | Stop at first failure or layout drift |

`tools/list` reflects the selected backend. Selecting an output crops the screenshot. It leaves keyboard focus and seat routing unchanged.

## Windows Sky Window2

December 2026 interface notes. [Computer Use](https://learn.chatgpt.com/docs/computer-use) · [Independent Window2 schema](https://github.com/DaoZhang0123/Lucid/blob/main/Docs/codex-computer-use-skill.md#sky-window2-api)

| Reported operation | kmscua counterpart |
|---|---|
| `list_windows`, `get_window`, `activate_window` | Desktop selection at launch. No per-window handle |
| `get_window_state` and [screenshot IDs](https://github.com/openai/codex/issues/50620) | Last successful full screenshot and display layout revision |
| `click` by index or screenshot position | Screenshot position only |
| `drag` from one endpoint to another | Same endpoint names. [Brush drag report](https://github.com/openai/codex/issues/27464) |
| `scroll`, `press_key`, `type_text` | Shared names. Check scroll units and focus before use |

The reported Window2 methods expose no pressure, tilt or eraser fields. [Windows implementation notes](https://kimigao.com/blog/codex-computer-use-windows/) are an independent account. A native [Windows pen API](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-injectsyntheticpointerinput) alone gives an agent no corresponding action.

## Other references

| Source | Distinction |
|---|---|
| [macOS Sky MCP](https://docs.ryuhq.com/docs/plugins/codex-computer-use), [schema notes](https://github.com/TheGuyWithoutH/mac-computer-use/blob/main/SPECS.md) | App-scoped state, indexed accessibility elements and window screenshots |
| [OpenAI Responses](https://developers.openai.com/api/docs/guides/tools-computer-use) | Model API with `computer_call.actions`. Path-based mouse drag, `keypress` and `type` |
| [Claude Code](https://code.claude.com/docs/en/computer-use) | Full-image coordinates across zoom and ordered action batches |
| [Gemini](https://ai.google.dev/gemini-api/docs/computer-use) | Normalized coordinate grid |
