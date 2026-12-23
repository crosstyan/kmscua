//! Sky-style actions over the current screenshot. KMS has no window
//! handles, so reject unsupported targets instead of silently ignoring them.
use super::*;

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum MouseButton {
    Left,
    Middle,
    Right,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Click {
    x: i32,
    y: i32,
    mouse_button: Option<MouseButton>,
    #[schemars(range(min = 1, max = 3))]
    click_count: Option<u32>,
    /// Optional modifiers such as "ctrl+shift".
    text: Option<String>,
    settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Drag {
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    /// Optional modifiers such as "shift".
    text: Option<String>,
    settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Move {
    x: i32,
    y: i32,
    settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Scroll {
    x: i32,
    y: i32,
    #[serde(rename = "scrollX", default)]
    #[schemars(range(min = -100, max = 100))]
    dx: i32,
    #[serde(rename = "scrollY", default)]
    #[schemars(range(min = -100, max = 100))]
    dy: i32,
    /// Optional modifiers such as "ctrl".
    text: Option<String>,
    settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PressKey {
    key: String,
    #[schemars(range(min = 1, max = 100))]
    repeat: Option<u32>,
    settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PenClick {
    x: i32,
    y: i32,
    #[serde(flatten)]
    style: PenStyle,
    /// Optional modifiers such as "alt".
    text: Option<String>,
    settle: Option<bool>,
}

// Reuse the flat tools' parameters and handlers, including bounds checks,
// timeline marks and settle. Backends without a pen advertise only Action.
#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Click(Click),
    Drag(Drag),
    Move(Move),
    Scroll(Scroll),
    PressKey(PressKey),
    TypeText(TypeParams),
    Screenshot(ScreenshotParams),
    Zoom(ZoomParams),
    Wait(WaitParams),
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
enum PenAction {
    PenClick(PenClick),
    PenStroke(PenStrokeParams),
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum Item {
    Basic(Action),
    Pen(PenAction),
}

impl CuaServer {
    pub(super) fn with_sky(mut self) -> Self {
        let pen = self.tool_router.map.contains_key("pen_stroke");
        for old in [
            "left_click",
            "right_click",
            "middle_click",
            "double_click",
            "triple_click",
            "left_click_drag",
            "mouse_move",
            "key",
            "type",
        ] {
            self.tool_router.remove_route(old);
        }
        self.tool_router.merge(Self::sky_router());
        if !pen {
            self.tool_router.remove_route("pen_click");
            let batch = &mut self.tool_router.map.get_mut("computer_batch").unwrap().attr;
            batch.input_schema =
                rmcp::handler::server::tool::schema_for_input::<BatchParams<Action>>()
                    .expect("valid mouse and keyboard batch schema");
        }
        self.with_identity(DEFAULT_NAME, "Start with screenshot or switch_display. Use x and y pixels from the last full image, even after zoom. Input goes to the live desktop. Selecting a monitor only crops screenshots. Check focus before typing. Click defaults to the primary button. Use settle=true for a follow-up screenshot, or end computer_batch with screenshot.")
    }

    async fn run_sky_item(&self, item: Item) -> Result<CallToolResult, ErrorData> {
        match item {
            Item::Basic(a) => match a {
                Action::Click(p) => self.sky_click(Parameters(p)).await,
                Action::Drag(p) => self.sky_drag(Parameters(p)).await,
                Action::Move(p) => self.sky_move(Parameters(p)).await,
                Action::Scroll(p) => self.sky_scroll(Parameters(p)).await,
                Action::PressKey(p) => self.sky_press_key(Parameters(p)).await,
                Action::TypeText(p) => self.type_text(Parameters(p)).await,
                Action::Screenshot(p) => self.screenshot(Parameters(p)).await,
                Action::Zoom(p) => self.zoom(Parameters(p)).await,
                Action::Wait(p) => self.wait(Parameters(p)).await,
            },
            Item::Pen(_) if !self.tool_router.map.contains_key("pen_stroke") => {
                Err(bad("pen unavailable"))
            }
            Item::Pen(PenAction::PenClick(p)) => self.sky_pen_click(Parameters(p)).await,
            Item::Pen(PenAction::PenStroke(p)) => self.pen_stroke(Parameters(p)).await,
        }
    }
}

#[tool_router(router = sky_router)]
impl CuaServer {
    #[tool(
        name = "click",
        description = "Click at screenshot pixels x,y. Defaults to one left (primary) click. Set click_count to 2 or 3 for a double or triple click."
    )]
    async fn sky_click(
        &self,
        Parameters(p): Parameters<Click>,
    ) -> Result<CallToolResult, ErrorData> {
        let coord = self.view.lock().unwrap().check(p.x, p.y)?;
        let count = p.click_count.unwrap_or(1);
        if !(1..=3).contains(&count) {
            return Err(bad("click_count must be 1, 2 or 3"));
        }
        let button = match p.mouse_button.unwrap_or(MouseButton::Left) {
            MouseButton::Left => Button::Left,
            MouseButton::Right => Button::Right,
            MouseButton::Middle => Button::Middle,
        };
        self.do_click(coord, button, count, &p.text).await?;
        self.done(
            format!("click {button:?} x{count} {coord:?}"),
            p.settle.unwrap_or(false),
        )
        .await
    }

    #[tool(
        name = "drag",
        description = "Drag the primary mouse button between two points in screenshot pixels, then release."
    )]
    async fn sky_drag(&self, Parameters(p): Parameters<Drag>) -> Result<CallToolResult, ErrorData> {
        let view = *self.view.lock().unwrap();
        let start = view.check(p.from_x, p.from_y)?;
        let end = view.check(p.to_x, p.to_y)?;
        self.do_drag(Some(start), end, &p.text).await?;
        self.done(
            format!("drag {start:?} -> {end:?}"),
            p.settle.unwrap_or(false),
        )
        .await
    }

    #[tool(
        name = "move",
        description = "Move the mouse to x,y in screenshot pixels without clicking."
    )]
    async fn sky_move(&self, Parameters(p): Parameters<Move>) -> Result<CallToolResult, ErrorData> {
        let coord = self.view.lock().unwrap().check(p.x, p.y)?;
        self.do_move(coord).await?;
        self.done(format!("move {coord:?}"), p.settle.unwrap_or(false))
            .await
    }

    #[tool(
        name = "scroll",
        description = "Scroll at screenshot pixels x,y. Use signed wheel ticks, positive scrollY down and positive scrollX right. Omitted axes are zero."
    )]
    async fn sky_scroll(
        &self,
        Parameters(p): Parameters<Scroll>,
    ) -> Result<CallToolResult, ErrorData> {
        let view = *self.view.lock().unwrap();
        view.check(p.x, p.y)?;
        if (p.dx == 0 && p.dy == 0) || p.dx.unsigned_abs().max(p.dy.unsigned_abs()) > 100 {
            return Err(bad(
                "give scrollX or scrollY in wheel ticks, 1 to 100 in either direction",
            ));
        }
        let (x, y) = view.to_scanout(p.x, p.y);
        let req = Request::Scroll {
            x,
            y,
            dx: p.dx,
            dy: p.dy,
            modifiers: modifiers(&p.text),
        };
        self.blocking(move |c| c.call(&req)).await?;
        self.done(
            format!("scroll {},{} by {},{}", p.x, p.y, p.dx, p.dy),
            p.settle.unwrap_or(false),
        )
        .await
    }

    #[tool(
        name = "press_key",
        description = "Press and release a key or chord in the focused window, e.g. Return, ctrl+s or alt+Tab."
    )]
    async fn sky_press_key(
        &self,
        Parameters(p): Parameters<PressKey>,
    ) -> Result<CallToolResult, ErrorData> {
        if !(1..=100).contains(&p.repeat.unwrap_or(1)) {
            return Err(bad("repeat must be between 1 and 100"));
        }
        self.key(Parameters(KeyParams {
            text: p.key,
            repeat: p.repeat,
            settle: p.settle,
        }))
        .await
    }

    #[tool(
        name = "type_text",
        description = "Type literal text in the focused field. Use press_key for shortcuts."
    )]
    async fn sky_type_text(&self, p: Parameters<TypeParams>) -> Result<CallToolResult, ErrorData> {
        self.type_text(p).await
    }

    #[tool(
        name = "pen_click",
        description = "Tap the stylus at screenshot pixels x,y for a dot or stamp. Pressure defaults to 0.5."
    )]
    async fn sky_pen_click(
        &self,
        Parameters(p): Parameters<PenClick>,
    ) -> Result<CallToolResult, ErrorData> {
        self.pen_click(Parameters(PenClickParams {
            coordinate: [p.x, p.y],
            style: p.style,
            text: p.text,
            settle: p.settle,
        }))
        .await
    }

    #[tool(
        name = "computer_batch",
        description = "Run actions in order. Each item has action plus the same arguments as the individual tool. Stops at the first failure. End with screenshot to inspect the result."
    )]
    async fn sky_batch(
        &self,
        Parameters(p): Parameters<BatchParams<Item>>,
    ) -> Result<CallToolResult, ErrorData> {
        let mut content = Vec::new();
        for (i, item) in p.actions.into_iter().enumerate() {
            match self.run_sky_item(item).await {
                Ok(result) => content.extend(
                    result
                        .content
                        .into_iter()
                        .filter(|c| !matches!(c.as_text(), Some(t) if t.text == "OK")),
                ),
                Err(e) => {
                    content.push(Content::text(format!(
                        "actions[{i}] failed: {}. Stopped after {i} completed actions.",
                        e.message
                    )));
                    return Ok(CallToolResult::error(content));
                }
            }
        }
        if content.is_empty() {
            return ok();
        }
        Ok(CallToolResult::success(content))
    }
}

#[cfg(test)]
mod tests;
