//! MCP stdio server. `sky` provides the default desktop action vocabulary.
//! `all` and `core` keep the original Claude-style mouse and keyboard tools.
//! Both profiles share the same backend, display, recording and tablet code.
//!
//! Coordinates a model passes are pixels of the last full `screenshot`; this
//! layer converts them to desktop pixels. `zoom` never changes that space.
//! `switch_display` narrows the full screenshot to one monitor; the daemon's
//! `origin` in each reply keeps the conversion right either way.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use kmscua_proto::{Button, CursorInfo, ImageFormat, RecordInfo, Rect, Request, ScreenshotInfo, Status};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, Content, Implementation, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router, ErrorData, ServerHandler, ServiceExt,
};
use schemars::JsonSchema;
use serde::Deserialize;

#[cfg(feature = "atspi")]
use crate::atspi;
use crate::{
    handedness::{self, Handedness},
    video, Backend,
};

mod pen;
mod sky;
pub use pen::{PenClickParams, PenPointParam, PenStrokeParams, PenStyle};

/// Cap screenshots and zooms to fit the terminal image renderer.
const MAX_IMAGE_SIDE: u32 = 2576;
/// How long a handedness answer is trusted before asking the compositor
/// again, so flipping the setting mid-session takes effect within seconds.
const HANDEDNESS_TTL: Duration = Duration::from_secs(5);
const NOT_EXECUTED: &str = "Not executed: an earlier computer action in this turn failed.";

/// Scale and origin of the last full screenshot: image px -> desktop px.
#[derive(Clone, Copy)]
struct View {
    scale: f32,
    ox: i32,
    oy: i32,
    /// Desktop size the screenshot was taken from (0 before the first shot).
    src_w: u32,
    image_size: (u32, u32),
    max_side: u32,
}

impl View {
    fn check(self, x: i32, y: i32) -> Result<[i32; 2], ErrorData> {
        let (w, h) = self.image_size;
        if w == 0 || h == 0 {
            return Err(bad("take a screenshot before sending coordinates"));
        }
        if x < 0 || y < 0 || x as u32 >= w || y as u32 >= h {
            return Err(bad(format!("({x}, {y}) outside the {w}x{h} screenshot")));
        }
        Ok([x, y])
    }

    fn to_scanout(self, x: i32, y: i32) -> (i32, i32) {
        (
            ((x as f32 * self.scale).round() as i32).saturating_add(self.ox),
            ((y as f32 * self.scale).round() as i32).saturating_add(self.oy),
        )
    }
}

struct RecState {
    started: Instant,
    started_wall: SystemTime,
    timeline: Vec<(f32, String)>,
}

/// Tools outside the vendor-shaped vocabulary; dropped by `--tools core`.
const EXTRA_TOOLS: &[&str] = &[
    "wait_for_stable",
    "wait_for_change",
    "record_start",
    "record_mark",
    "record_status",
    "record_stop",
    "record_frames",
    "get_focused",
];

#[derive(Clone)]
pub struct CuaServer {
    backend: Arc<dyn Backend>,
    view: Arc<Mutex<View>>,
    /// The monitor `switch_display` selected: full screenshots crop to it.
    /// None = the whole desktop.
    focus: Arc<Mutex<Option<Rect>>>,
    rec: Arc<Mutex<Option<RecState>>>,
    last_rec: Arc<Mutex<Option<PathBuf>>>,
    #[cfg(feature = "atspi")]
    ui: Arc<tokio::sync::Mutex<Option<atspi::Ui>>>,
    /// Left-handed setting of our pointer, with when it was read.
    hand: Arc<tokio::sync::Mutex<Option<(Instant, Handedness)>>>,
    max_side: u32,
    /// Server name and instructions sent at `initialize`.
    identity: Arc<(String, String)>,
    /// Server version at `initialize`; None = this crate's build stamp.
    version: Option<Arc<str>>,
    tool_router: ToolRouter<Self>,
}

const DEFAULT_NAME: &str = "kmscua";
const DEFAULT_INSTRUCTIONS: &str = "Computer use for Linux, below the compositor. Take a screenshot first; every coordinate you pass is in that image's pixels, and zoom never changes that. The screenshot shows every monitor side by side as the desktop is arranged; switch_display narrows it to one monitor and back to all. Actions answer OK and never leave a key or button held (except left_mouse_down). Left means the primary button and right the secondary, even when the desktop is set up left-handed. Use wait_for_stable after actions that trigger loading, or pass settle=true on the action. Use record_start/record_stop around a multi-step task when you need to see what happened between actions; ask for stills with record_frames.";

fn err(e: anyhow::Error) -> ErrorData {
    ErrorData::internal_error(format!("{e:#}"), None)
}

fn bad(msg: impl Into<String>) -> ErrorData {
    ErrorData::invalid_params(msg.into(), None)
}

// ---------- params: Claude family ----------

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotParams {
    /// Wait for the selected view to settle before capturing.
    pub settle: Option<bool>,
    /// Longest side of the returned image in pixels; default the server's
    /// --max-side (2576). Capped at 2576.
    pub max_side: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ZoomParams {
    /// Region of the last screenshot to magnify: [x0, y0, x1, y1]. Coordinates
    /// you pass to other tools still refer to the full-screen screenshot,
    /// never the zoomed image.
    pub region: [i32; 4],
    /// Longest side of the returned crop in pixels; default 2576 (capped).
    pub max_side: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ClickParams {
    /// [x, y] in the last screenshot's pixels.
    pub coordinate: [i32; 2],
    /// Modifier keys to hold during the click, e.g. "shift" or "ctrl+shift".
    pub text: Option<String>,
    /// Wait for the screen to settle afterwards and return a screenshot.
    pub settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MoveParams {
    /// [x, y] in the last screenshot's pixels.
    pub coordinate: [i32; 2],
}

#[derive(Deserialize, JsonSchema)]
pub struct DragParams {
    /// [x, y] where the drag ends.
    pub coordinate: [i32; 2],
    /// [x, y] where the drag starts. Omit to drag from the current cursor.
    pub start_coordinate: Option<[i32; 2]>,
    /// Modifier keys to hold during the drag.
    pub text: Option<String>,
    pub settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ScrollParams {
    /// [x, y] to scroll at. Omit to scroll at the current cursor.
    pub coordinate: Option<[i32; 2]>,
    /// "up", "down", "left" or "right".
    pub scroll_direction: String,
    /// Number of wheel ticks, 0-100.
    pub scroll_amount: u32,
    /// Modifier keys to hold while scrolling.
    pub text: Option<String>,
    pub settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TypeParams {
    /// Literal text to type.
    pub text: String,
    pub settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct KeyParams {
    /// xdotool-style key or chord: "Return", "ctrl+s", "alt+Tab", "Page_Down".
    pub text: String,
    /// Press the chord this many times, 1-100.
    pub repeat: Option<u32>,
    pub settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HoldKeyParams {
    /// xdotool-style key or chord to hold.
    pub text: String,
    /// Seconds to hold, 0-100.
    pub duration: f32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitParams {
    /// Seconds to wait, 0-100.
    pub duration: f32,
    /// Longest side of the returned image in pixels; default the server's
    /// --max-side (2576). Capped at 2576.
    pub max_side: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwitchDisplayParams {
    /// Connector name as `doctor` lists it ("DP-2", "HDMI-A-1"), "primary",
    /// or "all" for the whole desktop again.
    pub display: String,
    /// Longest side of the returned screenshot in pixels; default 2576
    /// (capped), so one 4K monitor comes back as 2576x1449.
    pub max_side: Option<u32>,
}

/// One item of `computer_batch`: the legacy single-tool action schema.
#[derive(Deserialize, JsonSchema, Clone)]
pub struct BatchAction {
    /// key | type | mouse_move | left_click | left_click_drag | right_click |
    /// middle_click | double_click | triple_click | scroll | hold_key |
    /// screenshot | cursor_position | left_mouse_down | left_mouse_up | wait | zoom
    pub action: String,
    pub coordinate: Option<[i32; 2]>,
    pub start_coordinate: Option<[i32; 2]>,
    pub text: Option<String>,
    pub scroll_direction: Option<String>,
    pub scroll_amount: Option<u32>,
    pub duration: Option<f32>,
    pub repeat: Option<u32>,
    pub region: Option<[i32; 4]>,
    pub max_side: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct BatchItem {
    #[serde(flatten)]
    pub base: BatchAction,
    /// For pen_stroke use [x,y], [x,y,pressure] or named points.
    pub points: Option<Vec<PenPointParam>>,
    pub smooth: Option<bool>,
    #[serde(flatten)]
    pub style: PenStyle,
}

#[derive(Deserialize, JsonSchema)]
pub struct BatchParams<T = BatchItem> {
    /// Executed in order. End with a screenshot to see the result.
    pub actions: Vec<T>,
}

// ---------- params: extras ----------

#[derive(Deserialize, JsonSchema)]
pub struct WaitStableParams {
    /// Region to watch in the last screenshot's pixels: [x, y, width, height].
    /// Default: whole screen. Use it to ignore a clock or a blinking caret.
    pub region: Option<[i32; 4]>,
    /// How long the region must stay unchanged, default 600 ms.
    pub quiet_ms: Option<u32>,
    /// Give up after this long, default 8000 ms.
    pub timeout_ms: Option<u32>,
    /// Fraction of pixels allowed to differ between samples, default 0.002.
    pub threshold: Option<f32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaitChangeParams {
    /// Region to watch in the last screenshot's pixels: [x, y, width, height].
    pub region: Option<[i32; 4]>,
    /// Give up after this long, default 8000 ms.
    pub timeout_ms: Option<u32>,
    /// Fraction of pixels that must differ from the starting frame, default 0.01.
    pub threshold: Option<f32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RecordStartParams {
    /// Base name for the file (no extension). Default: timestamp.
    pub name: Option<String>,
    /// Frames per second, default 15.
    pub fps: Option<u32>,
    /// Longest side of the video, default 1920.
    pub max_side: Option<u32>,
    /// Auto-stop after this many seconds, default 600.
    pub max_seconds: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RecordStopParams {
    /// Return a contact sheet of evenly spaced frames (default true).
    pub sheet: Option<bool>,
    /// Number of tiles on the sheet, default 6.
    pub tiles: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RecordMarkParams {
    /// Free text stamped into the timeline at the current time.
    pub note: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct RecordFramesParams {
    /// Recording file; default: the last one stopped in this session.
    pub path: Option<String>,
    /// Exact times in seconds to extract.
    pub at: Option<Vec<f32>>,
    /// Extract one frame every N seconds.
    pub every: Option<f32>,
    /// Extract frames where the region changed: the fraction (0..1) of
    /// pixels that must differ from the previous frame. Every frame is
    /// compared, so this catches a one-frame flicker. 0.005 for small
    /// widgets, 0.02 for a panel; 0 lists every frame. Overrides `every`.
    pub scene: Option<f32>,
    /// Between these two timeline entries (indices from record_stop).
    pub between: Option<[u32; 2]>,
    /// Only this part of the screen, [x, y, width, height] in the last
    /// screenshot's pixels: frames are cropped to it and `scene` looks only
    /// at it.
    pub region: Option<[i32; 4]>,
    /// Max frames returned, default 8 (up to 24 as separate images, 60 on a sheet).
    pub max: Option<u32>,
    /// Longest side of each frame, default 800.
    pub max_side: Option<u32>,
    /// Return all frames tiled into one image, reading order, instead of one
    /// image per frame. Cheaper and easier to compare; default false.
    pub sheet: Option<bool>,
}

// ---------- helpers ----------

fn modifiers(text: &Option<String>) -> Vec<String> {
    match text.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => vec![t.to_string()],
        _ => vec![],
    }
}

fn ok() -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::success(vec![Content::text("OK")]))
}

impl CuaServer {
    fn to_scanout(&self, x: i32, y: i32) -> (i32, i32) {
        self.view.lock().unwrap().to_scanout(x, y)
    }

    fn rect_to_scanout(&self, x: i32, y: i32, w: i32, h: i32) -> Rect {
        let (sx, sy) = self.to_scanout(x, y);
        let s = self.view.lock().unwrap().scale;
        Rect {
            x: sx,
            y: sy,
            width: (w as f32 * s).round().max(1.0) as u32,
            height: (h as f32 * s).round().max(1.0) as u32,
        }
    }

    fn region_xywh(&self, r: Option<[i32; 4]>) -> Option<Rect> {
        r.map(|[x, y, w, h]| self.rect_to_scanout(x, y, w, h))
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn Backend) -> anyhow::Result<T> + Send + 'static,
    ) -> Result<T, ErrorData> {
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || f(&*backend))
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
            .map_err(err)
    }

    fn mark(&self, what: impl Into<String>) {
        if let Some(r) = self.rec.lock().unwrap().as_mut() {
            r.timeline.push((r.started.elapsed().as_secs_f32(), what.into()));
        }
    }

    async fn cursor_scanout(&self) -> Result<(i32, i32), ErrorData> {
        let reply = self.blocking(|c| c.call(&Request::Cursor)).await?;
        let c: CursorInfo = reply.data().map_err(err)?;
        Ok((c.x + c.hot_x, c.y + c.hot_y))
    }

    /// Full screenshot (of the focused display, if one is selected). Updates
    /// the coordinate view. Image only.
    async fn shot_full_side(&self, max_side: Option<u32>) -> Result<Content, ErrorData> {
        let max_side = max_side.unwrap_or(self.max_side).clamp(16, MAX_IMAGE_SIDE);
        let region = *self.focus.lock().unwrap();
        let reply = self
            .blocking(move |c| {
                c.call(&Request::Screenshot {
                    max_side: Some(max_side),
                    format: ImageFormat::Png,
                    quality: None,
                    cursor: Some(true),
                    region,
                })
            })
            .await?;
        let info: ScreenshotInfo = reply.data().map_err(err)?;
        *self.view.lock().unwrap() = View {
            scale: info.scale,
            ox: info.origin_x,
            oy: info.origin_y,
            src_w: info.source_width,
            image_size: (info.width, info.height),
            max_side,
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(&reply.payload);
        Ok(Content::image(b64, info.mime))
    }

    /// A follow-up image should preserve the current coordinate system.
    async fn shot_full(&self) -> Result<Content, ErrorData> {
        let side = self.view.lock().unwrap().max_side;
        self.shot_full_side(Some(side)).await
    }

    /// Region screenshot. Does not touch the view.
    async fn shot_region(&self, region: Rect, max_side: Option<u32>) -> Result<Content, ErrorData> {
        let max_side = Some(max_side.unwrap_or(MAX_IMAGE_SIDE).clamp(16, MAX_IMAGE_SIDE));
        let reply = self
            .blocking(move |c| {
                c.call(&Request::Screenshot {
                    max_side,
                    format: ImageFormat::Png,
                    quality: None,
                    cursor: Some(true),
                    region: Some(region),
                })
            })
            .await?;
        let info: ScreenshotInfo = reply.data().map_err(err)?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&reply.payload);
        Ok(Content::image(b64, info.mime))
    }

    fn sample(backend: &dyn Backend, region: Option<Rect>) -> anyhow::Result<Vec<u8>> {
        let reply = backend.call(&Request::Screenshot {
            max_side: Some(320),
            format: ImageFormat::Png,
            quality: None,
            cursor: Some(false),
            region,
        })?;
        Ok(image::load_from_memory(&reply.payload)?.into_rgba8().into_raw())
    }

    fn changed_ratio(a: &[u8], b: &[u8]) -> f32 {
        if a.len() != b.len() || a.is_empty() {
            return 1.0;
        }
        let n = a.len() / 4;
        let mut diff = 0usize;
        for i in 0..n {
            let o = i * 4;
            let d = (a[o] as i32 - b[o] as i32).abs()
                + (a[o + 1] as i32 - b[o + 1] as i32).abs()
                + (a[o + 2] as i32 - b[o + 2] as i32).abs();
            if d > 48 {
                diff += 1;
            }
        }
        diff as f32 / n as f32
    }

    async fn wait_stable_inner(
        &self,
        region: Option<Rect>,
        quiet_ms: u32,
        timeout_ms: u32,
        threshold: f32,
    ) -> Result<(bool, f32, f32), ErrorData> {
        let region = region.or(*self.focus.lock().unwrap());
        self.blocking(move |c| {
            let t0 = Instant::now();
            let mut prev = Self::sample(c, region)?;
            let mut quiet_since = Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(120));
                let cur = Self::sample(c, region)?;
                let last_ratio = Self::changed_ratio(&prev, &cur);
                if last_ratio > threshold {
                    quiet_since = Instant::now();
                }
                prev = cur;
                if quiet_since.elapsed() >= Duration::from_millis(quiet_ms as u64) {
                    return Ok((true, t0.elapsed().as_secs_f32(), last_ratio));
                }
                if t0.elapsed() >= Duration::from_millis(timeout_ms as u64) {
                    return Ok((false, t0.elapsed().as_secs_f32(), last_ratio));
                }
            }
        })
        .await
    }

    /// Tail of every action: `OK`, or with `settle`, a settled screenshot.
    async fn done(&self, what: String, settle: bool) -> Result<CallToolResult, ErrorData> {
        self.mark(what);
        if !settle {
            return ok();
        }
        let (stable, secs, _) = self.wait_stable_inner(None, 600, 8000, 0.002).await?;
        Ok(CallToolResult::success(vec![
            Content::text(if stable {
                format!("OK; screen settled after {secs:.1}s")
            } else {
                format!("OK; screen still changing after {secs:.1}s")
            }),
            self.shot_full().await?,
        ]))
    }

    // ----- primitive actions shared by the flat tools and computer_batch -----

    /// The backend's answer when it has one (an X server whose XTEST
    /// buttons no desktop setting swaps), else the desktop's own setting.
    async fn detect_hand(&self) -> Handedness {
        match self.backend.handedness() {
            Some(h) => h,
            None => handedness::detect().await,
        }
    }

    /// Tools speak of left and right as primary and secondary; this is the
    /// physical button that means that on this desktop right now.
    async fn physical(&self, logical: Button) -> Button {
        let mut hand = self.hand.lock().await;
        if !matches!(&*hand, Some((at, _)) if at.elapsed() < HANDEDNESS_TTL) {
            let h = self.detect_hand().await;
            if hand.as_ref().map(|(_, old)| old.swapped) != Some(h.swapped) {
                log::info!("buttons {}: {}", if h.swapped { "swapped" } else { "normal" }, h.source);
            }
            *hand = Some((Instant::now(), h));
        }
        hand.as_ref().map(|(_, h)| h.physical(logical)).unwrap_or(logical)
    }

    async fn do_click(&self, coord: [i32; 2], button: Button, count: u32, text: &Option<String>) -> Result<(), ErrorData> {
        let (x, y) = self.to_scanout(coord[0], coord[1]);
        let button = self.physical(button).await;
        let m = modifiers(text);
        self.blocking(move |c| c.call(&Request::Click { x, y, button, count, modifiers: m }))
            .await
            .map(|_| ())
    }

    async fn do_move(&self, coord: [i32; 2]) -> Result<(), ErrorData> {
        let (x, y) = self.to_scanout(coord[0], coord[1]);
        self.blocking(move |c| c.call(&Request::PointerMove { x, y })).await.map(|_| ())
    }

    async fn do_drag(&self, start: Option<[i32; 2]>, end: [i32; 2], text: &Option<String>) -> Result<(), ErrorData> {
        let (fx, fy) = match start {
            Some(s) => self.to_scanout(s[0], s[1]),
            None => self.cursor_scanout().await?,
        };
        let (tx, ty) = self.to_scanout(end[0], end[1]);
        let m = modifiers(text);
        let button = self.physical(Button::Left).await;
        self.blocking(move |c| {
            c.call(&Request::Drag {
                from_x: fx,
                from_y: fy,
                to_x: tx,
                to_y: ty,
                button,
                steps: 16,
                modifiers: m,
            })
        })
        .await
        .map(|_| ())
    }

    async fn do_scroll(&self, coord: Option<[i32; 2]>, dir: &str, amount: u32, text: &Option<String>) -> Result<(), ErrorData> {
        let (x, y) = match coord {
            Some(c) => self.to_scanout(c[0], c[1]),
            None => self.cursor_scanout().await?,
        };
        let n = amount.min(100) as i32;
        let (dx, dy) = match dir.to_ascii_lowercase().as_str() {
            "up" => (0, -n),
            "down" => (0, n),
            "left" => (-n, 0),
            "right" => (n, 0),
            other => return Err(bad(format!("scroll_direction must be up|down|left|right, got {other}"))),
        };
        let m = modifiers(text);
        self.blocking(move |c| c.call(&Request::Scroll { x, y, dx, dy, modifiers: m }))
            .await
            .map(|_| ())
    }

    async fn do_key(&self, text: &str, repeat: u32) -> Result<(), ErrorData> {
        let combo = text.to_string();
        let n = repeat.clamp(1, 100);
        self.blocking(move |c| {
            for _ in 0..n {
                c.call(&Request::KeyCombo { keys: vec![combo.clone()] })?;
            }
            Ok(())
        })
        .await
    }

    async fn do_hold_key(&self, text: &str, duration: f32) -> Result<(), ErrorData> {
        let combo = text.to_string();
        let secs = duration.clamp(0.0, 100.0);
        self.blocking(move |c| {
            c.call_timeout(&Request::KeyHold { keys: vec![combo], seconds: secs }, Duration::from_secs_f32(secs + 20.0))
        })
        .await
        .map(|_| ())
    }

    async fn do_type(&self, text: &str) -> Result<(), ErrorData> {
        let t = text.to_string();
        self.blocking(move |c| crate::type_text(c, &t)).await
    }

    async fn do_button(&self, button: Button, down: bool) -> Result<(), ErrorData> {
        let button = self.physical(button).await;
        self.blocking(move |c| c.call(&Request::PointerButton { button, down }))
            .await
            .map(|_| ())
    }

    async fn do_cursor_position(&self) -> Result<String, ErrorData> {
        // The hardware cursor plane reflects an injected move only after the
        // next compositor frame (measured: stale at 0 ms, correct at 50 ms).
        tokio::time::sleep(Duration::from_millis(60)).await;
        let (x, y) = self.cursor_scanout().await?;
        let v = *self.view.lock().unwrap();
        Ok(format!(
            "X={}, Y={}",
            ((x - v.ox) as f32 / v.scale).round() as i32,
            ((y - v.oy) as f32 / v.scale).round() as i32
        ))
    }

    async fn do_zoom(&self, region: [i32; 4], max_side: Option<u32>) -> Result<Content, ErrorData> {
        let [x0, y0, x1, y1] = region;
        let view = *self.view.lock().unwrap();
        view.check(x0, y0)?;
        if x1 <= x0 || y1 <= y0 {
            return Err(bad("zoom region must be [x0, y0, x1, y1] with x1 > x0 and y1 > y0"));
        }
        view.check(x1 - 1, y1 - 1)?;
        let rect = self.rect_to_scanout(x0, y0, x1 - x0, y1 - y0);
        self.shot_region(rect, max_side).await
    }

    fn rec_path_or_last(&self, p: Option<String>) -> Result<PathBuf, ErrorData> {
        if let Some(p) = p {
            return Ok(PathBuf::from(p));
        }
        self.last_rec
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| bad("no recording in this session; pass `path` or call record_stop first"))
    }

    /// `get_focused` when the backend has no answer of its own.
    #[cfg(feature = "atspi")]
    async fn atspi_focused(&self) -> Result<String, ErrorData> {
        let mut ui = self.ui.lock().await;
        if ui.is_none() {
            *ui = Some(atspi::Ui::connect().await.map_err(err)?);
        }
        match ui.as_ref().unwrap().get_focused().await {
            Ok(t) => Ok(t),
            Err(e) => {
                *ui = None;
                Err(err(e))
            }
        }
    }

    #[cfg(not(feature = "atspi"))]
    async fn atspi_focused(&self) -> Result<String, ErrorData> {
        Err(ErrorData::internal_error(
            "get_focused is unavailable: this backend does not answer it and the server was built without the atspi feature",
            None,
        ))
    }

    /// Run one batch action. Returns the content to append.
    async fn run_batch_action(&self, item: &BatchItem) -> Result<Vec<Content>, ErrorData> {
        let a = &item.base;
        let need = |v: &Option<[i32; 2]>, what: &str| -> Result<[i32; 2], ErrorData> {
            v.ok_or_else(|| bad(format!("{what} needs `coordinate`")))
        };
        let need_text = |v: &Option<String>, what: &str| -> Result<String, ErrorData> {
            v.clone().ok_or_else(|| bad(format!("{what} needs `text`")))
        };
        let ok_text = |s: &str| vec![Content::text(s.to_string())];
        let what = a.action.as_str();
        let out = match what {
            "screenshot" => vec![self.shot_full_side(a.max_side.or(Some(self.max_side))).await?],
            "zoom" => vec![self.do_zoom(a.region.ok_or_else(|| bad("zoom needs `region`"))?, a.max_side).await?],
            "cursor_position" => ok_text(&self.do_cursor_position().await?),
            "mouse_move" => {
                self.do_move(need(&a.coordinate, what)?).await?;
                ok_text("OK")
            }
            "left_click" | "right_click" | "middle_click" | "double_click" | "triple_click" => {
                let (button, count) = match what {
                    "right_click" => (Button::Right, 1),
                    "middle_click" => (Button::Middle, 1),
                    "double_click" => (Button::Left, 2),
                    "triple_click" => (Button::Left, 3),
                    _ => (Button::Left, 1),
                };
                self.do_click(need(&a.coordinate, what)?, button, count, &a.text).await?;
                ok_text("OK")
            }
            "left_click_drag" => {
                self.do_drag(a.start_coordinate, need(&a.coordinate, what)?, &a.text).await?;
                ok_text("OK")
            }
            "left_mouse_down" => {
                self.do_button(Button::Left, true).await?;
                ok_text("OK")
            }
            "left_mouse_up" => {
                self.do_button(Button::Left, false).await?;
                ok_text("OK")
            }
            "scroll" => {
                let dir = a.scroll_direction.clone().ok_or_else(|| bad("scroll needs `scroll_direction`"))?;
                self.do_scroll(a.coordinate, &dir, a.scroll_amount.unwrap_or(3), &a.text).await?;
                ok_text("OK")
            }
            "type" => {
                self.do_type(&need_text(&a.text, what)?).await?;
                ok_text("OK")
            }
            "key" => {
                self.do_key(&need_text(&a.text, what)?, a.repeat.unwrap_or(1)).await?;
                ok_text("OK")
            }
            "hold_key" => {
                self.do_hold_key(&need_text(&a.text, what)?, a.duration.unwrap_or(1.0)).await?;
                ok_text("OK")
            }
            "wait" => {
                tokio::time::sleep(Duration::from_secs_f32(a.duration.unwrap_or(1.0).clamp(0.0, 100.0))).await;
                vec![self.shot_full_side(a.max_side.or(Some(self.max_side))).await?]
            }
            "pen_click" | "pen_stroke" if !self.tool_router.map.contains_key(what) => {
                return Err(bad("pen gestures require cua mcp with cuad and --tools all"));
            }
            "pen_click" => {
                self.do_pen_click(need(&a.coordinate, what)?, &item.style, &a.text).await?;
                ok_text("OK")
            }
            "pen_stroke" => {
                let pts = item.points.as_deref().ok_or_else(|| bad("pen_stroke needs `points`"))?;
                self.do_pen_stroke(pts, &item.style, item.smooth, a.duration, &a.text).await?;
                ok_text("OK")
            }
            other => return Err(bad(format!("unknown action {other}"))),
        };
        self.mark(format!("batch {what}"));
        Ok(out)
    }
}

// ---------- tools ----------

#[tool_router]
impl CuaServer {
    pub fn new(backend: Arc<dyn Backend>, max_side: u32, core_only: bool) -> Self {
        let mut tool_router = Self::tool_router();
        if core_only {
            for t in EXTRA_TOOLS {
                tool_router.remove_route(t);
            }
        }
        if core_only || !backend.supports_pen() {
            tool_router.remove_route("pen_click");
            tool_router.remove_route("pen_stroke");
            let batch = &mut tool_router.map.get_mut("computer_batch").unwrap().attr;
            batch.input_schema = rmcp::handler::server::tool::schema_for_input::<BatchParams<BatchAction>>()
                .expect("valid core batch schema");
        } else {
            let batch = &mut tool_router.map.get_mut("computer_batch").unwrap().attr;
            batch.description = Some("Run actions in order, including pen_click and pen_stroke. Use one pen_stroke per pen lift. Stops at the first failure. End with screenshot to see the result.".into());
        }
        Self {
            backend,
            view: Arc::new(Mutex::new(View { scale: 1.0, ox: 0, oy: 0, src_w: 0, image_size: (0, 0), max_side })),
            focus: Arc::new(Mutex::new(None)),
            rec: Arc::new(Mutex::new(None)),
            last_rec: Arc::new(Mutex::new(None)),
            #[cfg(feature = "atspi")]
            ui: Arc::new(tokio::sync::Mutex::new(None)),
            hand: Arc::new(tokio::sync::Mutex::new(None)),
            max_side,
            identity: Arc::new((DEFAULT_NAME.to_string(), DEFAULT_INSTRUCTIONS.to_string())),
            version: None,
            tool_router,
        }
    }

    /// Replace the descriptions of the named tools (unknown names are
    /// ignored), for a backend whose tools behave differently from cuad's:
    /// stills instead of an MP4, say. The parameters stay as they are.
    pub fn with_descriptions<'a>(mut self, descriptions: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        for (name, text) in descriptions {
            if let Some(route) = self.tool_router.map.get_mut(name) {
                route.attr.description = Some(text.to_string().into());
            }
        }
        self
    }

    /// Present the server under another name and instructions than cua's.
    pub fn with_identity(mut self, name: impl Into<String>, instructions: impl Into<String>) -> Self {
        self.identity = Arc::new((name.into(), instructions.into()));
        self
    }

    /// Report another version at `initialize` (the embedding binary's own).
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(Arc::from(version.into()));
        self
    }

    // ----- Claude family -----

    #[tool(
        name = "screenshot",
        description = "Take a screenshot of the whole screen, hardware cursor included, straight from the GPU scanout (works on Wayland, X11, lock screen and login screen, no dialog). The returned image is what subsequent click coordinates are relative to. `max_side` overrides the default 2576 px long side (capped at 2576)."
    )]
    async fn screenshot(&self, Parameters(p): Parameters<ScreenshotParams>) -> Result<CallToolResult, ErrorData> {
        if p.settle.unwrap_or(false) {
            let _ = self.wait_stable_inner(None, 600, 8000, 0.002).await?;
        }
        self.mark("screenshot");
        let max_side = p.max_side.or(Some(self.max_side));
        Ok(CallToolResult::success(vec![self.shot_full_side(max_side).await?]))
    }

    #[tool(
        name = "zoom",
        description = "Magnify a region [x0, y0, x1, y1] of the last screenshot at up to 2576 px (or `max_side`), to read small text or fine detail. Coordinates you pass to other tools still refer to the full-screen screenshot, never the zoomed image."
    )]
    async fn zoom(&self, Parameters(p): Parameters<ZoomParams>) -> Result<CallToolResult, ErrorData> {
        self.mark(format!("zoom {:?}", p.region));
        Ok(CallToolResult::success(vec![self.do_zoom(p.region, p.max_side).await?]))
    }

    #[tool(name = "left_click", description = "Click the left (primary) mouse button at [x, y]. `text` holds modifier keys during the click.")]
    async fn left_click(&self, Parameters(p): Parameters<ClickParams>) -> Result<CallToolResult, ErrorData> {
        self.do_click(p.coordinate, Button::Left, 1, &p.text).await?;
        self.done(format!("left_click {:?}", p.coordinate), p.settle.unwrap_or(false)).await
    }

    #[tool(name = "right_click", description = "Click the right (secondary, context-menu) mouse button at [x, y].")]
    async fn right_click(&self, Parameters(p): Parameters<ClickParams>) -> Result<CallToolResult, ErrorData> {
        self.do_click(p.coordinate, Button::Right, 1, &p.text).await?;
        self.done(format!("right_click {:?}", p.coordinate), p.settle.unwrap_or(false)).await
    }

    #[tool(name = "middle_click", description = "Click the middle mouse button at [x, y].")]
    async fn middle_click(&self, Parameters(p): Parameters<ClickParams>) -> Result<CallToolResult, ErrorData> {
        self.do_click(p.coordinate, Button::Middle, 1, &p.text).await?;
        self.done(format!("middle_click {:?}", p.coordinate), p.settle.unwrap_or(false)).await
    }

    #[tool(name = "double_click", description = "Double-click the left mouse button at [x, y].")]
    async fn double_click(&self, Parameters(p): Parameters<ClickParams>) -> Result<CallToolResult, ErrorData> {
        self.do_click(p.coordinate, Button::Left, 2, &p.text).await?;
        self.done(format!("double_click {:?}", p.coordinate), p.settle.unwrap_or(false)).await
    }

    #[tool(name = "triple_click", description = "Triple-click the left mouse button at [x, y], e.g. to select a line.")]
    async fn triple_click(&self, Parameters(p): Parameters<ClickParams>) -> Result<CallToolResult, ErrorData> {
        self.do_click(p.coordinate, Button::Left, 3, &p.text).await?;
        self.done(format!("triple_click {:?}", p.coordinate), p.settle.unwrap_or(false)).await
    }

    #[tool(
        name = "left_click_drag",
        description = "Click and drag the left mouse button from `start_coordinate` (or the current cursor) to `coordinate`."
    )]
    async fn left_click_drag(&self, Parameters(p): Parameters<DragParams>) -> Result<CallToolResult, ErrorData> {
        self.do_drag(p.start_coordinate, p.coordinate, &p.text).await?;
        self.done(format!("left_click_drag {:?} -> {:?}", p.start_coordinate, p.coordinate), p.settle.unwrap_or(false))
            .await
    }

    #[tool(
        name = "pen_click",
        description = "Tap with the stylus at [x,y] in screenshot pixels. Use for dots or stamps. Returns OK or a screenshot with settle=true."
    )]
    async fn pen_click(&self, Parameters(p): Parameters<PenClickParams>) -> Result<CallToolResult, ErrorData> {
        self.do_pen_click(p.coordinate, &p.style, &p.text).await?;
        self.done(format!("pen_click {:?}", p.coordinate), p.settle.unwrap_or(false)).await
    }

    #[tool(
        name = "pen_stroke",
        description = "Draw one continuous stylus stroke in screenshot pixels. Try points=[[100,200,0.3],[180,140,1],[260,200,0.3]], smooth=true for a tapered arc. Pressure and tilt interpolate. Use computer_batch for separate strokes or settle=true for a screenshot."
    )]
    async fn pen_stroke(&self, Parameters(p): Parameters<PenStrokeParams>) -> Result<CallToolResult, ErrorData> {
        self.do_pen_stroke(&p.points, &p.style, p.smooth, p.duration, &p.text).await?;
        self.done(format!("pen_stroke {} pts", p.points.len()), p.settle.unwrap_or(false)).await
    }

    #[tool(name = "mouse_move", description = "Move the cursor to [x, y] without clicking.")]
    async fn mouse_move(&self, Parameters(p): Parameters<MoveParams>) -> Result<CallToolResult, ErrorData> {
        self.do_move(p.coordinate).await?;
        self.done(format!("mouse_move {:?}", p.coordinate), false).await
    }

    #[tool(name = "left_mouse_down", description = "Press and hold the left mouse button at the current cursor position. Pair with left_mouse_up.")]
    async fn left_mouse_down(&self) -> Result<CallToolResult, ErrorData> {
        self.do_button(Button::Left, true).await?;
        self.done("left_mouse_down".into(), false).await
    }

    #[tool(name = "left_mouse_up", description = "Release the left mouse button.")]
    async fn left_mouse_up(&self) -> Result<CallToolResult, ErrorData> {
        self.do_button(Button::Left, false).await?;
        self.done("left_mouse_up".into(), false).await
    }

    #[tool(name = "cursor_position", description = "Get the current cursor position in the last screenshot's pixels.")]
    async fn cursor_position(&self) -> Result<CallToolResult, ErrorData> {
        let s = self.do_cursor_position().await?;
        Ok(CallToolResult::success(vec![Content::text(s)]))
    }

    #[tool(
        name = "scroll",
        description = "Scroll at [x, y] (or the current cursor) in `scroll_direction` by `scroll_amount` wheel ticks. `text` holds modifier keys while scrolling."
    )]
    async fn scroll(&self, Parameters(p): Parameters<ScrollParams>) -> Result<CallToolResult, ErrorData> {
        self.do_scroll(p.coordinate, &p.scroll_direction, p.scroll_amount, &p.text).await?;
        self.done(
            format!("scroll {} x{} at {:?}", p.scroll_direction, p.scroll_amount, p.coordinate),
            p.settle.unwrap_or(false),
        )
        .await
    }

    #[tool(
        name = "type",
        description = "Type a string of text into the focused control. Uses the Wayland keyboard layout when available and pastes unmapped characters through the clipboard."
    )]
    async fn type_text(&self, Parameters(p): Parameters<TypeParams>) -> Result<CallToolResult, ErrorData> {
        self.do_type(&p.text).await?;
        let shown: String = p.text.chars().take(40).collect();
        self.done(format!("type {shown:?}"), p.settle.unwrap_or(false)).await
    }

    #[tool(
        name = "key",
        description = "Press a key or key combination using xdotool syntax: \"Return\", \"ctrl+s\", \"alt+Tab\", \"Page_Down\", \"super\". Fully released afterwards. `repeat` presses it several times."
    )]
    async fn key(&self, Parameters(p): Parameters<KeyParams>) -> Result<CallToolResult, ErrorData> {
        self.do_key(&p.text, p.repeat.unwrap_or(1)).await?;
        self.done(format!("key {}", p.text), p.settle.unwrap_or(false)).await
    }

    #[tool(name = "hold_key", description = "Hold a key or chord down for `duration` seconds, then release it.")]
    async fn hold_key(&self, Parameters(p): Parameters<HoldKeyParams>) -> Result<CallToolResult, ErrorData> {
        self.do_hold_key(&p.text, p.duration).await?;
        self.done(format!("hold_key {} {:.1}s", p.text, p.duration), false).await
    }

    #[tool(name = "wait", description = "Wait for `duration` seconds, then take a screenshot.")]
    async fn wait(&self, Parameters(p): Parameters<WaitParams>) -> Result<CallToolResult, ErrorData> {
        let secs = p.duration.clamp(0.0, 100.0);
        tokio::time::sleep(Duration::from_secs_f32(secs)).await;
        self.mark(format!("wait {secs}s"));
        let max_side = p.max_side.or(Some(self.max_side));
        Ok(CallToolResult::success(vec![self.shot_full_side(max_side).await?]))
    }

    #[tool(
        name = "switch_display",
        description = "Restrict screenshots to one monitor (by connector name as doctor lists them, or \"primary\"), or pass \"all\" to see the whole desktop again. Returns a screenshot of the selection at up to 2576 px (or `max_side`); coordinates you pass afterwards are pixels of that screenshot. Use it when a window lives on a side monitor that is small in the full-desktop view."
    )]
    async fn switch_display(&self, Parameters(p): Parameters<SwitchDisplayParams>) -> Result<CallToolResult, ErrorData> {
        let want = p.display.trim();
        let status: Status = self.blocking(|c| c.call(&Request::Status)?.data()).await?;
        let placed: Vec<_> = status.displays.iter().filter(|d| d.desktop.is_some()).collect();
        let chosen = if want.eq_ignore_ascii_case("all") {
            None
        } else if want.eq_ignore_ascii_case("primary") {
            Some(placed.iter().find(|d| (d.scale - 1.0).abs() < 1e-3).or(placed.first()).ok_or_else(|| bad("no display is placed"))?.desktop)
        } else {
            let key = want.to_ascii_uppercase().replace("HDMI-A-", "HDMI-");
            Some(
                placed
                    .iter()
                    .find(|d| d.name.to_ascii_uppercase().replace("HDMI-A-", "HDMI-") == key)
                    .ok_or_else(|| {
                        bad(format!(
                            "no placed display named {want}; available: {}, primary, all",
                            placed.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")
                        ))
                    })?
                    .desktop,
            )
        };
        *self.focus.lock().unwrap() = chosen.flatten();
        // If capture fails, reject coordinates until we have a fresh image.
        self.view.lock().unwrap().image_size = (0, 0);
        self.mark(format!("switch_display {want}"));
        Ok(CallToolResult::success(vec![self.shot_full_side(p.max_side).await?]))
    }

    #[tool(
        name = "computer_batch",
        description = "Run actions in order. Each item takes action and its parameters. Stops at the first failure. End with screenshot to see the result."
    )]
    async fn computer_batch(&self, Parameters(p): Parameters<BatchParams>) -> Result<CallToolResult, ErrorData> {
        let mut content = Vec::new();
        let mut failed = false;
        for (i, a) in p.actions.iter().enumerate() {
            if failed {
                content.push(Content::text(format!("[{i}] {}: {NOT_EXECUTED}", a.base.action)));
                continue;
            }
            match self.run_batch_action(a).await {
                Ok(items) => {
                    content.push(Content::text(format!("[{i}] {}", a.base.action)));
                    content.extend(items);
                }
                Err(e) => {
                    failed = true;
                    content.push(Content::text(format!("[{i}] {} failed: {}", a.base.action, e.message)));
                }
            }
        }
        if failed {
            Ok(CallToolResult::error(content))
        } else {
            Ok(CallToolResult::success(content))
        }
    }

    // ----- extras -----

    #[tool(
        name = "wait_for_stable",
        description = "Block until the screen (or a region) has stopped changing for quiet_ms, then take a screenshot. Use after an action that triggers loading or animation instead of guessing a wait. Reports whether it settled or timed out."
    )]
    async fn wait_for_stable(&self, Parameters(p): Parameters<WaitStableParams>) -> Result<CallToolResult, ErrorData> {
        let region = self.region_xywh(p.region);
        let (stable, secs, ratio) = self
            .wait_stable_inner(region, p.quiet_ms.unwrap_or(600), p.timeout_ms.unwrap_or(8000), p.threshold.unwrap_or(0.002))
            .await?;
        self.mark(format!("wait_for_stable -> {}", if stable { "settled" } else { "timeout" }));
        Ok(CallToolResult::success(vec![
            Content::text(format!(
                "{} after {:.1}s (last change ratio {:.4})",
                if stable { "settled" } else { "timed out, still changing" },
                secs,
                ratio
            )),
            self.shot_full().await?,
        ]))
    }

    #[tool(
        name = "wait_for_change",
        description = "Block until the screen (or a region) differs from how it looks now by at least threshold, then take a screenshot. Confirms an action had an effect without polling."
    )]
    async fn wait_for_change(&self, Parameters(p): Parameters<WaitChangeParams>) -> Result<CallToolResult, ErrorData> {
        let region = self.region_xywh(p.region).or(*self.focus.lock().unwrap());
        let timeout = p.timeout_ms.unwrap_or(8000);
        let threshold = p.threshold.unwrap_or(0.01);
        let (changed, secs, ratio) = self
            .blocking(move |c| {
                let t0 = Instant::now();
                let base = Self::sample(c, region)?;
                loop {
                    std::thread::sleep(Duration::from_millis(120));
                    let cur = Self::sample(c, region)?;
                    let r = Self::changed_ratio(&base, &cur);
                    if r >= threshold {
                        return Ok((true, t0.elapsed().as_secs_f32(), r));
                    }
                    if t0.elapsed() >= Duration::from_millis(timeout as u64) {
                        return Ok((false, t0.elapsed().as_secs_f32(), r));
                    }
                }
            })
            .await?;
        self.mark(format!("wait_for_change -> {}", if changed { "changed" } else { "timeout" }));
        Ok(CallToolResult::success(vec![
            Content::text(format!(
                "{} after {:.1}s (change ratio {:.4})",
                if changed { "changed" } else { "timed out, no change" },
                secs,
                ratio
            )),
            self.shot_full().await?,
        ]))
    }

    #[tool(
        name = "record_start",
        description = "Start recording the screen to an H.264 MP4 (hardware encoder when available). Every tool call you make while recording is stamped into a timeline. Stop with record_stop; it returns a manifest and a contact sheet, never the video."
    )]
    async fn record_start(&self, Parameters(p): Parameters<RecordStartParams>) -> Result<CallToolResult, ErrorData> {
        let name = p.name.clone();
        let reply = self
            .blocking(move |c| {
                c.call(&Request::RecordStart {
                    name,
                    fps: p.fps,
                    max_side: p.max_side,
                    bitrate_kbps: None,
                    max_seconds: p.max_seconds,
                    cursor: Some(true),
                })
            })
            .await?;
        let info: RecordInfo = reply.data().map_err(err)?;
        let path = PathBuf::from(info.path.clone().unwrap_or_default());
        *self.rec.lock().unwrap() = Some(RecState {
            started: Instant::now(),
            started_wall: SystemTime::now(),
            timeline: vec![(0.0, "record_start".into())],
        });
        Ok(CallToolResult::success(vec![Content::text(format!(
            "recording {} at {}x{} {} fps with {}",
            path.display(),
            info.width,
            info.height,
            info.fps,
            info.codec.unwrap_or_default()
        ))]))
    }

    #[tool(name = "record_mark", description = "Stamp a note into the recording timeline at the current time.")]
    async fn record_mark(&self, Parameters(p): Parameters<RecordMarkParams>) -> Result<CallToolResult, ErrorData> {
        if self.rec.lock().unwrap().is_none() {
            return Err(bad("not recording"));
        }
        self.mark(format!("mark: {}", p.note));
        ok()
    }

    #[tool(name = "record_status", description = "Whether a recording is active, and its frame count and duration so far.")]
    async fn record_status(&self) -> Result<CallToolResult, ErrorData> {
        let reply = self.blocking(|c| c.call(&Request::RecordStatus)).await?;
        let info: RecordInfo = reply.data().map_err(err)?;
        Ok(CallToolResult::success(vec![Content::text(serde_json::to_string_pretty(&info).unwrap_or_default())]))
    }

    #[tool(
        name = "record_stop",
        description = "Stop the recording. Returns the MP4 path, duration, the numbered timeline of every action taken while recording (for record_frames `between`), and a contact sheet of evenly spaced frames."
    )]
    async fn record_stop(&self, Parameters(p): Parameters<RecordStopParams>) -> Result<CallToolResult, ErrorData> {
        let reply = self.blocking(|c| c.call(&Request::RecordStop)).await?;
        let info: RecordInfo = reply.data().map_err(err)?;
        let state = self.rec.lock().unwrap().take();
        let path = PathBuf::from(info.path.clone().unwrap_or_default());
        *self.last_rec.lock().unwrap() = Some(path.clone());
        let mut lines = vec![format!(
            "recording {} | {:.1}s, {} frames at {} fps, {}x{}, {} | finalized={} {}",
            path.display(),
            info.seconds,
            info.frames,
            info.fps,
            info.width,
            info.height,
            info.codec.clone().unwrap_or_default(),
            info.finalized.unwrap_or(false),
            info.error.clone().unwrap_or_default()
        )];
        let (started_wall, timeline) = match &state {
            Some(s) => (s.started_wall, s.timeline.clone()),
            None => (SystemTime::now() - Duration::from_secs_f32(info.seconds.max(0.0)), Vec::new()),
        };
        // The recording covers the whole desktop even when screenshots are
        // focused on one display, so the manifest's source size comes from
        // the daemon, not the view.
        let source = self
            .blocking(|c| c.call(&Request::Status))
            .await
            .ok()
            .and_then(|r| r.data::<Status>().ok())
            .map(|s| (s.desktop.width, s.desktop.height))
            .unwrap_or((0, 0));
        let manifest = video::manifest_from(&info, started_wall, source, &timeline);
        let _ = video::write_manifest(&path, &manifest);
        lines[0].push_str(&format!(" | started {} | manifest {}", manifest.started_at, video::manifest_path(&path).display()));
        if !timeline.is_empty() {
            lines.push("timeline:".into());
            for (i, (t, what)) in timeline.iter().enumerate() {
                lines.push(format!("  [{i}] {t:7.2}s  {what}"));
            }
        }
        let mut content = vec![Content::text(lines.join("\n"))];
        if p.sheet.unwrap_or(true) && info.finalized.unwrap_or(false) {
            let tiles = p.tiles.unwrap_or(6).clamp(1, 16);
            let dur = info.seconds.max(0.1);
            let p2 = path.clone();
            match self.blocking(move |_| video::contact_sheet(&p2, dur, tiles, 480)).await {
                Ok((png, times)) => {
                    content.push(Content::text(format!(
                        "contact sheet, tiles left to right, top to bottom, at seconds: {}",
                        times.iter().map(|t| format!("{t:.1}")).collect::<Vec<_>>().join(", ")
                    )));
                    content.push(Content::image(base64::engine::general_purpose::STANDARD.encode(&png), "image/png"));
                }
                Err(e) => content.push(Content::text(format!("contact sheet unavailable: {}", e.message))),
            }
        }
        Ok(CallToolResult::success(content))
    }

    #[tool(
        name = "record_frames",
        description = "Extract still frames from a recording: at exact seconds (`at`), every N seconds (`every`), where a region changed frame by frame (`scene` + `region`), or between two timeline entries (`between`). Returns the frames with timestamps, one image each or tiled on one sheet (`sheet`). With `scene` it also lists every run of changed frames, so a flicker shows up even when it is not among the returned frames."
    )]
    async fn record_frames(&self, Parameters(p): Parameters<RecordFramesParams>) -> Result<CallToolResult, ErrorData> {
        let path = self.rec_path_or_last(p.path.clone())?;
        let sheet = p.sheet.unwrap_or(false);
        let max = p.max.unwrap_or(8).clamp(1, if sheet { 60 } else { 24 }) as usize;
        let side = p.max_side.unwrap_or(800).clamp(64, 2000);
        let (t0, t1) = match p.between {
            Some([a, b]) => {
                let tl = video::read_timeline(&path).map_err(err)?;
                let get = |i: u32| tl.get(i as usize).map(|(t, _)| *t).ok_or_else(|| bad(format!("no timeline entry {i}")));
                (Some(get(a)?), Some(get(b)?))
            }
            None => (None, None),
        };
        let view = *self.view.lock().unwrap();
        let p2 = path.clone();
        let (frames, note) = self
            .blocking(move |_| {
                let dur = video::duration(&p2)?;
                let (vw, vh, fps) = video::probe(&p2)?;
                // Region: screenshot px -> scanout px (view) -> video px (manifest scale).
                let crop = p.region.and_then(|[x, y, w, h]| {
                    let sx = |v: i32| (v as f32 * view.scale).round() as i32;
                    let (x, y, w, h) = (sx(x) + view.ox, sx(y) + view.oy, sx(w), sx(h));
                    match video::read_manifest(&p2) {
                        Ok(m) if m.scale > 0.0 => video::crop_from_scanout(&m, x, y, w, h),
                        _ => {
                            let f = if view.src_w > 0 { vw as f32 / view.src_w as f32 } else { 1.0 };
                            let g = |v: i32| (v as f32 * f).round().max(0.0) as u32;
                            video::Crop { x: g(x), y: g(y), w: g(w).max(2), h: g(h).max(2) }.clamp_to(vw, vh)
                        }
                    }
                });
                let (a, b) = (t0.unwrap_or(0.0), t1.unwrap_or(dur));
                let mut note = String::new();
                let times: Vec<f32> = if let Some(at) = p.at.clone() {
                    at
                } else if let Some(th) = p.scene {
                    let th = th.clamp(0.0, 1.0);
                    let (runs, n) = video::changes(&p2, a, b, crop, th)?;
                    let where_ = match crop {
                        Some(c) => format!("region {}x{} at {},{} of the {vw}x{vh} video", c.w, c.h, c.x, c.y),
                        None => format!("whole {vw}x{vh} frame"),
                    };
                    note = video::describe_runs(&runs, n, fps, a, b, th, &where_) + "\n";
                    if runs.is_empty() {
                        vec![a, b]
                    } else {
                        video::run_times(&runs, fps, a)
                    }
                } else {
                    let step = p.every.unwrap_or(((b - a) / (max as f32 - 1.0).max(1.0)).max(0.1));
                    let mut v = Vec::new();
                    let mut t = a;
                    while t <= b + 1e-3 {
                        v.push(t);
                        t += step;
                    }
                    v
                };
                let times = video::thin(times, max);
                let cols = if sheet { (times.len() as f32).sqrt().ceil().clamp(1.0, 6.0) as u32 } else { 1 };
                let side = if sheet { side.min((1920 / cols).max(160)) } else { side };
                let frames = video::frames_at(&p2, &times, side, crop)?;
                if sheet && frames.len() > 1 {
                    let png = video::tile(&frames.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>(), cols)?;
                    note.push_str(&format!("{} tiles, {cols} across, reading order, at seconds: ", frames.len()));
                    note.push_str(&frames.iter().map(|(t, _)| format!("{t:.2}")).collect::<Vec<_>>().join(", "));
                    return Ok((vec![(f32::NAN, png)], note));
                }
                Ok((frames, note))
            })
            .await?;
        let mut content = Vec::new();
        if frames.len() == 1 && frames[0].0.is_nan() {
            content.push(Content::text(format!("{note}\nfrom {}", path.display())));
            content.push(Content::image(base64::engine::general_purpose::STANDARD.encode(&frames[0].1), "image/png"));
            return Ok(CallToolResult::success(content));
        }
        content.push(Content::text(format!(
            "{note}{} frames from {} at seconds: {}",
            frames.len(),
            path.display(),
            frames.iter().map(|(t, _)| format!("{t:.2}")).collect::<Vec<_>>().join(", ")
        )));
        for (t, png) in frames {
            content.push(Content::text(format!("t={t:.2}s")));
            content.push(Content::image(base64::engine::general_purpose::STANDARD.encode(&png), "image/png"));
        }
        Ok(CallToolResult::success(content))
    }

    #[tool(
        name = "get_focused",
        description = "Read, through the accessibility bus, which application and window are active and what element has keyboard focus: its role, name, states, the exact text it holds and the caret position. Use it instead of zoom when you need text verbatim (a path, a number, what you just typed). Coverage depends on the app: GTK, Qt, terminals and Electron with accessibility on answer well; Flutter, GL canvases, video and games expose little or nothing, so a thin answer means the app is silent, not that the field is empty. Trust the screenshot when they disagree. Nothing here changes the screen."
    )]
    async fn get_focused(&self) -> Result<CallToolResult, ErrorData> {
        let text = match self.blocking(|b| b.focused().transpose()).await? {
            Some(t) => t,
            None => self.atspi_focused().await?,
        };
        Ok(CallToolResult::success(vec![Content::text(text)]))
    }

    #[tool(name = "doctor", description = "Report whether capture, input, clipboard paste and recording are available and why not.")]
    async fn doctor(&self) -> Result<CallToolResult, ErrorData> {
        // Fresh, and into the cache: doctor is where a wrong guess gets noticed.
        let h = self.detect_hand().await;
        *self.hand.lock().await = Some((Instant::now(), h.clone()));
        let d = self.blocking(move |c| Ok(c.doctor(Some(h)))).await?;
        Ok(CallToolResult::success(vec![Content::text(d)]))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CuaServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                self.identity.0.clone(),
                self.version.as_deref().unwrap_or(env!("KMSCUA_BUILD")).to_string(),
            ))
            .with_instructions(self.identity.1.clone())
    }
}

/// What `cua mcp` takes on its command line.
#[derive(Clone, Debug, Default)]
pub struct ServeOptions {
    /// Longest side of screenshots sent to the model; None = 2576.
    pub max_side: Option<u32>,
    /// Only the vendor-shaped tools (`--tools core`).
    pub core_only: bool,
    /// Display-scoped Sky actions in place of the legacy mouse and keyboard tools.
    pub sky: bool,
    /// Server name at `initialize`; None = "kmscua".
    pub name: Option<String>,
    /// Instructions at `initialize`; None = cua's (GPU scanout wording).
    pub instructions: Option<String>,
    /// `(tool, description)` pairs replacing cua's tool descriptions; empty
    /// keeps them all.
    pub descriptions: Vec<(String, String)>,
    /// Server version at `initialize`; None = cua's build stamp.
    pub version: Option<String>,
}

/// Serve the tools on stdio with `backend` answering the requests, until
/// the client hangs up. This is all `cua mcp` does.
pub async fn serve_stdio(backend: Arc<dyn Backend>, opts: ServeOptions) -> anyhow::Result<()> {
    let mut server = CuaServer::new(backend, opts.max_side.unwrap_or(MAX_IMAGE_SIDE), opts.core_only);
    if opts.sky {
        server = server.with_sky();
    }
    if opts.name.is_some() || opts.instructions.is_some() {
        let name = opts.name.unwrap_or_else(|| DEFAULT_NAME.to_string());
        let instructions = opts.instructions.unwrap_or_else(|| DEFAULT_INSTRUCTIONS.to_string());
        server = server.with_identity(name, instructions);
    }
    server = server.with_descriptions(opts.descriptions.iter().map(|(n, d)| (n.as_str(), d.as_str())));
    if let Some(v) = opts.version {
        server = server.with_version(v);
    }
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let Some(first_line) = preflight_initialize(&mut stdin, &mut stdout).await? else {
        return Ok(());
    };
    let reader = tokio::io::AsyncReadExt::chain(std::io::Cursor::new(first_line.into_bytes()), stdin);
    let running = server.serve((reader, stdout)).await?;
    running.waiting().await?;
    Ok(())
}

/// Answer pre-`initialize` JSON-RPC requests (such as `server/discover` sent by
/// some MCP clients) with `-32601 Method not found` until `initialize` arrives,
/// returning that line so `rmcp` can run the standard handshake.
async fn preflight_initialize<R, W>(reader: &mut R, writer: &mut W) -> anyhow::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return Ok(Some(line));
        };
        if val.get("method").and_then(|m| m.as_str()) == Some("initialize") {
            return Ok(Some(line));
        }
        if let Some(id) = val.get("id").filter(|id| !id.is_null()) {
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            });
            let mut bytes = serde_json::to_vec(&resp)?;
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            writer.flush().await?;
        }
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::preflight_initialize;

    #[tokio::test]
    async fn answers_server_discover_before_initialize() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{}}\n",
        );
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(input.as_bytes()));
        let mut writer = Vec::new();
        let init = preflight_initialize(&mut reader, &mut writer).await.unwrap();
        assert_eq!(init.as_deref(), Some("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{}}\n"));
        let out = String::from_utf8(writer).unwrap();
        let resp: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["error"]["code"], -32601);
    }
}

#[cfg(test)]
mod tests;
