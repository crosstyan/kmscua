# Vendor computer-use tool shapes

These **2026-12** notes compare tool names, arguments and results from vendor
documentation, captured schemas and independent reports. The Codex column
covers the macOS MCP interface. Windows uses a [window-based API](#windows-sky-window2).

## 1. Side by side

| Concept | Anthropic `computer_toolset_20260801` (GA) / Claude Code MCP | Codex macOS (Sky MCP, 10 tools) | OpenAI Responses `computer` (9 actions) | Gemini 4 / 3.x `computer_use` (`ENVIRONMENT_DESKTOP`, 17 actions) |
|---|---|---|---|---|
| Observe | `screenshot {}`; `zoom {region:[x0,y0,x1,y1]}` | `get_app_state {app, disableDiff?}` → AX tree text + window screenshot | `screenshot {}` (`detail: "original"`) | `take_screenshot {intent}` (0–999 grid; every action takes `intent`) |
| Apps / Policy | Claude Code: `request_access`, `list_granted_applications`, `open_application`, `switch_display` | `list_apps {}`; `requirements.toml` `[features].computer_use`; Chrome/Excel/PowerPoint extensions | none (or `exec_py` / `exec_js` / `AsyncBrowserToolset`) | `ENVIRONMENT_BROWSER` / `ENVIRONMENT_DESKTOP` / `ENVIRONMENT_MOBILE`; custom `yield_to_user` |
| Click | `left_click / right_click / middle_click / double_click / triple_click {coordinate?:[x,y], text?}` | `click {app, element_index?:string, x?, y?, click_count?, mouse_button?}` | `click {x,y,button,keys?}`, `double_click` | `click / double_click / triple_click / middle_click / right_click {x,y,intent}` |
| Press/Move | `mouse_move {coordinate}`; `left_mouse_down/up {}` | none | `move {x,y,keys?}` | `mouse_down / mouse_up / move {x,y,intent}` |
| Drag | `left_click_drag {start_coordinate?, coordinate, text?}` | `drag {app, from_x, from_y, to_x, to_y}` | `drag {path:[{x,y}] or [[x,y]], keys?}` | `drag_and_drop {start_x,start_y,end_x,end_y,intent}` |
| Scroll | `scroll {coordinate?, scroll_direction, scroll_amount:int, text?}` | `scroll {app, element_index, direction, pages?:number}` | `scroll {x,y,scroll_x,scroll_y,keys?}` (~100 px/tick) | `scroll {x,y,direction,magnitude_in_pixels?:300,intent}` |
| Type | `type {text}` | `type_text {app, text}`; `set_value {app, element_index, value}`; `select_text {…}` | `type {text}` | `type {text, press_enter?:false, intent}` |
| Keys | `key {text:"ctrl+s", repeat?}`; `hold_key {text, duration}` | `press_key {app, key}` (xdotool syntax) | `keypress {keys:[…]}` | `press_key / key_down / key_up {key,intent}`; `hotkey {keys:[…],intent}` |
| AX actions | none | `perform_secondary_action {app, element_index, action}` | none | none |
| Wait | `wait {duration}` | none | `wait {}` (~2 s) | `wait {seconds?:1, intent}` |
| Batch | Claude Code `computer_batch {actions:[…]}`; API: several `tool_use` blocks per turn | none | `computer_call.actions[]` | one or parallel function calls |
| Clipboard | Claude Code `read_clipboard`, `write_clipboard {text}` | none | none | none |

## 2. Claude family (`--tools all` and `--tools core`)

`computer_toolset_20260801` is **GA** (no beta header required). It is a flat toolset
(`toolset_name: "computer"`) rather than a single `computer {action}` enum. Members:
`screenshot, zoom, left_click, right_click, middle_click, double_click, triple_click,
left_click_drag, mouse_move, left_mouse_down, left_mouse_up, cursor_position, scroll,
type, key, hold_key, wait`.

API configuration & overhead (2026-12):

- Per-member controls via `configs: { <member>: { enabled, defer_loading } }`,
  `allowed_callers: ["direct"]`, and prompt-cache breakpoints via `cache_control`.
- Total schema overhead is ~4,520–4,590 input tokens across the full toolset; disabling
  `zoom` saves ~410 input tokens.
- `coordinate` is optional on all click and scroll members (omitting it acts at the
  current cursor position). The drag member is spelled `left_click_drag`.

Parameter vocabulary:

```
coordinate        [x, y] in screenshot pixels (optional on clicks & scroll -> current cursor)
start_coordinate  [x, y], left_click_drag only; omit to drag from the current cursor
text              type: the text | key/hold_key: xdotool chord | click/scroll: modifiers to hold
scroll_direction  up | down | left | right
scroll_amount     integer ticks, 0-100
duration          seconds, 0-100 (hold_key, wait)
repeat            1-100 (key)
region            [x0, y0, x1, y1] (zoom)
```

Claude Code's own MCP keeps the legacy single-tool schema for `computer_batch` items:

```json
{"action": {"enum": ["key","type","mouse_move","left_click","left_click_drag","right_click",
  "middle_click","double_click","triple_click","scroll","hold_key","screenshot",
  "cursor_position","left_mouse_down","left_mouse_up","wait"]},
 "coordinate": [x, y], "start_coordinate": [x, y], "text": "...",
 "scroll_direction": "...", "scroll_amount": 0, "duration": 0, "repeat": 1}
```

Return conventions:

- `screenshot` → one image block, nothing else.
- Every other action → the text `OK`.
- `cursor_position` → `X=512, Y=384`.
- A failed batch item stops the batch; later items answer
  `Not executed: an earlier computer action in this turn failed.`
- Coordinates are full-display screenshot pixels. After `zoom`, coordinates still refer
  to the full-screen screenshot, never the zoomed image.
- Screenshot scale: `min(1, 2576/long_edge, sqrt(3.75MP/total_px))`; 1080p is the
  documented cost/accuracy balance, 720p and 1366x768 are the cheap options.
- Descriptions that matter: "The returned image is what subsequent click coordinates are
  relative to"; xdotool key names (`Return`, `ctrl+s`, `alt+Tab`, `Page_Down`).

Claude Code adds `request_access`, `list_granted_applications`, `open_application`,
`switch_display`, `read_clipboard`, `write_clipboard`, and hides non-approved apps from
the compositor. kmscua implements `switch_display` (connector name, `primary` or
`all`); the rest is not implemented.

Sources: https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool ,
https://code.claude.com/docs/en/computer-use , Claude Code `computer-use-mcp` tool source
as mirrored at https://github.com/claude-code-best/claude-code (unofficial mirror).

## 3. Codex / ChatGPT Desktop Sky

### macOS Sky MCP

The [macOS tool list](https://docs.ryuhq.com/docs/plugins/codex-computer-use)
has ten app-scoped tools. The captured MCP schemas use `additionalProperties: false`.
As of 2026-12, policy configuration moved from `$CODEX_HOME/computer-use/config.toml` to
`requirements.toml` under `[features].computer_use`, alongside official Chrome, Excel,
and PowerPoint extensions.

```jsonc
list_apps   {}                     // running + used in the last 14 days, with usage counts
get_app_state {app, disableDiff?}  // "must be called once per assistant turn before interacting"
click       {app, element_index?: string, x?, y?, click_count?: int, mouse_button?: left|right|middle}
drag        {app, from_x, from_y, to_x, to_y}
scroll      {app, element_index: string, direction, pages?: number (fractional ok)}
type_text   {app, text}
set_value   {app, element_index, value}
select_text {app, element_index, text, prefix?, suffix?, selection_type?: text|cursor_before|cursor_after}  // schema unverified
press_key   {app, key}             // xdotool syntax: "a", "Return", "Tab", "super+c", "Up", "KP_0"
perform_secondary_action {app, element_index, action}   // e.g. Expand, Raise, Show Menu
```

`get_app_state` returns `[text, image]`. The text grammar:

```
App=com.apple.finder (pid 1106)
Window: "open-codex-computer-use", App: Finder.
    0 standard window open-codex-computer-use, ID: FinderWindow, Secondary Actions: Raise
        1 split group
            2 scroll area
                3 outline sidebar
                    4 row (selectable, expanded) Value: Favorites, Secondary Actions: Collapse
           47 search text field (settable, string)
The focused UI element is 2 outline.
```

Line grammar: `<index> <role words> (<states>) <title>, Value: …, ID: …, Description: …,
Help: …, Placeholder: …, Secondary Actions: A, B`, four-space indent per depth, indices in
DFS order, stable only within one snapshot (diffs keep IDs of unchanged nodes). Every
action returns a refreshed, diffed tree plus screenshot, not `OK`. Errors are text with
`isError: true`: `appNotFound("iTerm2")`, `Computer Use is not active for '{app}'. You
first must call get_app_state…`. Coordinates are window-scoped screenshot pixels.

The bundled SKILL.md tells the model: call `get_app_state` first and again after every
action; prefer `element_index` over coordinates; the tree comes back as a diff unless
`disableDiff: true`; `app` may be a display name, path, process name or bundle id; do not
guess `perform_secondary_action` names.

Mapping onto Linux: AT-SPI2 roles, states and `Action` interface map onto the grammar
directly; `set_value` and `select_text` map to `EditableText` / `Text`; the window
screenshot is a kmscua region crop at the AT-SPI window extents. This is the TODO.

For independent accounts of the macOS workflow see
[pi-codex-cua](https://github.com/manaflow-ai/pi-codex-cua/blob/main/README.md)
and [mac-computer-use](https://github.com/TheGuyWithoutH/mac-computer-use/blob/main/SPECS.md).

### Windows Sky Window2

On Windows, [Computer Use acts on the foreground desktop](https://learn.chatgpt.com/docs/computer-use).
An [independent copy of the Window2 interface](https://github.com/DaoZhang0123/Lucid/blob/main/Docs/codex-computer-use-skill.md#sky-window2-api)
lists 13 JavaScript methods on `@oai/sky`. Each action targets a window.

| Task | Methods and arguments |
|---|---|
| Find or open | `list_apps()`, `launch_app({app})`, `list_windows()`, `get_window({id, app?})`, `activate_window({window})` |
| Observe | `get_window_state({window, include_screenshot?, include_text?})` returns screenshots by default. Request text for the indexed accessibility tree. |
| Point | `click` takes a window and either a numeric `element_index` or screenshot coordinates. `scroll({window, x, y, scrollX, scrollY, screenshotId?})` |
| Drag | `drag({window, from_x, from_y, to_x, to_y, screenshotId?})` |
| Edit | `press_key`, `type_text`, `set_value`, `perform_secondary_action` |

A [Windows field test](https://github.com/openai/codex/issues/50620) uses the
latest screenshot ID with click and drag coordinates. [Photoshop brush drags](https://github.com/openai/codex/issues/27464)
worked as mouse gestures. The reported drag schema has two endpoints and no
path, pressure, tilt or eraser fields. For those controls, kmscua exposes
`pen_stroke` and `pen_click`.

[Kimi Gao reports](https://kimigao.com/blog/codex-computer-use-windows/) that
Sky uses UI Automation, Windows Graphics Capture and `SendInput` for mouse
and keyboard events. The cited interface exposes no equivalent of Windows'
[synthetic pen input](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-injectsyntheticpointerinput).

### kmscua's default profile

`cua mcp --tools sky` combines the desktop click fields, drag endpoints,
`press_key`, `type_text` and the Windows scroll field names. The compositor
still chooses where input goes. The profile uses screenshot coordinates
and signed wheel ticks. It does not implement window handles, screenshot
IDs, indexed accessibility actions or the Sky JavaScript transport.
The names are a usability choice. The reports above do not establish what
an agent was trained on. See the [MCP examples](../README.md#mcp-server-cua-mcp--xcua-mcp).

## 4. OpenAI Responses API (3 patterns)

As of 2026-12, OpenAI documents three distinct computer-use patterns on the Responses API:

1. **Native `computer` tool**: emits `computer_call.actions[]` with
   `click{x,y,button: left|right|wheel|back|forward, keys?}`,
   `double_click{x,y,keys?}`, `drag{path:[{x,y}] or [[x,y]], keys?}`,
   `keypress{keys:[]}`, `move{x,y,keys?}`, `screenshot{}`,
   `scroll{x,y,scroll_x,scroll_y,keys?}` (`scroll_x`/`scroll_y` are pixel deltas, ~100 px
   per wheel unit), `type{text}`, `wait{}`. The caller replies with
   `computer_call_output {output: {type: "computer_screenshot", image_url: data-url,
   detail: "original"}}` and must acknowledge `pending_safety_checks`.
2. **Persistent code-execution runtime** (featured primary recipe for `gpt-6-astra` /
   `gpt-6.3-astra`): `exec_py` driving `pyautogui` with `display()` (to emit images back
   to the model) and `log()`, or `exec_js` driving Playwright in a persistent session.
3. **SDK semantic `AsyncBrowserToolset`**: high-level browser primitives (`read_page`,
   `type`, `click`, `confirm`) for semantic DOM automation without raw pixel loops.

Source: https://developers.openai.com/api/docs/guides/tools-computer-use

## 5. Google Gemini 4 / 3.x `computer_use`

No longer browser-only. Supports three environments — `ENVIRONMENT_BROWSER`,
**`ENVIRONMENT_DESKTOP`**, and `ENVIRONMENT_MOBILE` — across `gemini-4-carbon`,
`gemini-4-neon`, `gemini-helium`, `gemini-4-hydrogen`, `gemini-3.8-flash`, and
`gemini-3.5-flash-lite`.

`ENVIRONMENT_DESKTOP` defines **17 predefined actions** on a 0–999 normalized coordinate
grid. Every action includes an `intent: str` parameter describing the step:

| Group | Action & parameters |
|---|---|
| Pointer clicks | `click`, `double_click`, `triple_click`, `middle_click`, `right_click` `{x, y, intent}` |
| Pointer state & motion | `mouse_down`, `mouse_up`, `move` `{x, y, intent}` |
| Drag | `drag_and_drop` `{start_x, start_y, end_x, end_y, intent}` |
| Scroll | `scroll` `{x, y, direction, magnitude_in_pixels?: 300, intent}` |
| Text | `type` `{text, press_enter?: false, intent}` |
| Keys | `press_key`, `key_down`, `key_up` `{key, intent}`; `hotkey` `{keys: list[str], intent}` |
| Observe & timing | `take_screenshot` `{intent}`; `wait` `{seconds?: 1, intent}` |

Policy & extension hooks: `excluded_predefined_functions` trims unused actions,
`disabled_safety_policies` and `enable_prompt_injection_detection` control built-in
guardrails (`safety_decision: require_confirmation` still requires acknowledgement),
and custom tools such as `yield_to_user` allow human handoff.

Source: https://ai.google.dev/gemini-api/docs/computer-use

## 6. Open-Weight & Other Vendor Shapes (2026-12)

- **Qwen3-VL**: 1000×1000 normalized grid, single JSON `<tool_call>` `computer_use`
  with actions `left_click`, `right_click`, `double_click`, `triple_click_coordinate`,
  `middle_click_coordinate`, `drag_and_drop`, `mouse_move`, `type`, `key_press`,
  `scroll`, `wait`, `terminate`.
- **ByteDance UI-TARS (1.5 / 2)**: pixel-level unified grammar (`click(point=[x,y])`,
  `type(content=...)`, `hotkey(keys=[...])`, `scroll(direction, amount)`) covering both
  desktop GUI and CLI actions.
- **Zhipu GLM-4.5V / GLM-5**: 1000-scaled normalized `[x1, y1, x2, y2]` bounding boxes
  (`<|begin_of_box|>...<|end_of_box|>`) paired with XML `<tool_call><arg_key>` invocations
  and `<think>` reasoning traces.
- **DeepSeek Harness (DSH) & xAI Grok Bot**: DSH exposes a modular
  `cua_driver_native__action` (`click|move|press|type|scroll|drag|screenshot`); Grok Bot
  runs inside a cloud VM with managed approval and auth handoff.
- **OpenAI Skydive (real-time WebRTC CUA)**: continuous H.264/H.265 video + Opus audio
  stream over LiveKit WebRTC with DataChannel batched JSON commands (`move`, `click`,
  `drag`, `type`, `hotkey`, `launch`), frame generation fences, and multi-display
  thumbnail packing into a single video frame.

## 7. Rules kmscua follows

1. Copy names and parameter spellings exactly, including the odd ones.
2. Flat tools, not a `computer {action}` enum, except inside `computer_batch`.
3. Actions answer `OK`; `screenshot` is image only; `cursor_position` is `X=…, Y=…`.
4. Extras (`settle`, `wait_for_stable`, `wait_for_change`, `record_*`, `pen_*`) are
   separate tools or optional parameters.
5. Descriptions are prompt text; reuse the vendor wording where it carries a rule.
