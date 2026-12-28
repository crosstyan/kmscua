mod pen;
mod pin;
mod sky;
mod stdio;

#[cfg(test)]
mod stdio_tests;
#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use kmscua::{Button, CursorInfo, ImageFormat, Rect, Request, ScreenshotInfo, Status};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, Content, Implementation, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router, ErrorData, ServerHandler,
};
use schemars::JsonSchema;
use serde::Deserialize;

#[cfg(feature = "atspi")]
use kmscua_desktop::atspi;
use kmscua_desktop::{backend::Endpoint, handedness::Handedness, session::SessionPolicy, Backend};

use pen::{PenStrokeParams, PenStyle};
use pin::{EndpointState, LeftButtonState};
use stdio::LazySignalState;

pub use stdio::{serve_stdio, serve_stdio_lazy};

const MAX_IMAGE_SIDE: u32 = 2576;
const HANDEDNESS_TTL: Duration = Duration::from_secs(5);
const DEFAULT_NAME: &str = "kmscua";
const DEFAULT_INSTRUCTIONS: &str = "Start with screenshot. Use its pixels even after zoom. switch_display only crops the view. Check focus before typing. Use settle=true or end computer_batch with screenshot.";
const EMPTY_PRIVATE_DESKTOP_HINT: &str =
    "No app windows on this private desktop yet. Start an app with private-desktop/control DIR run -- PROGRAM.";
const LAZY_DOCTOR_DESCRIPTION: &str =
    "Start the lazy private desktop if not yet running, and report capture, input, session directory and app launch prefix.";

enum Until {
    Changed,
    Stable(u32),
}

#[derive(Clone, Copy)]
struct View {
    source: Rect,
    image_size: (u32, u32),
    max_side: u32,
    layout_rev: u64,
}

impl View {
    fn edge(pos: u32, image: u32, source: u32) -> u32 {
        ((u64::from(pos) * u64::from(source) + u64::from(image / 2)) / u64::from(image)) as u32
    }

    fn point(self, x: i32, y: i32) -> Result<(i32, i32), ErrorData> {
        let (w, h) = self.image_size;
        if x < 0 || y < 0 || x as u32 >= w || y as u32 >= h {
            return Err(bad(format!("({x}, {y}) outside the {w}x{h} screenshot")));
        }
        let r = self.source;
        Ok((
            r.x.saturating_add_unsigned(Self::edge(x as u32, w, r.width)),
            r.y.saturating_add_unsigned(Self::edge(y as u32, h, r.height)),
        ))
    }

    fn crop(self, [x, y, w, h]: [i32; 4]) -> Result<Rect, ErrorData> {
        let (sx, sy) = self.point(x, y)?;
        let (iw, ih) = self.image_size;
        if w <= 0 || h <= 0 || w as u32 > iw - x as u32 || h as u32 > ih - y as u32 {
            return Err(bad("region outside screenshot or empty"));
        }
        Ok(Rect {
            x: sx,
            y: sy,
            width: Self::edge(x as u32 + w as u32, iw, self.source.width) - sx.abs_diff(self.source.x),
            height: Self::edge(y as u32 + h as u32, ih, self.source.height) - sy.abs_diff(self.source.y),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
enum DisplayTarget {
    All,
    Primary,
    Connector(String),
}

#[derive(Clone)]
enum Screen {
    AwaitingFrame(DisplayTarget),
    Ready { target: DisplayTarget, region: Option<Rect>, view: View },
}

impl Screen {
    fn target(&self) -> DisplayTarget {
        match self {
            Self::AwaitingFrame(t) | Self::Ready { target: t, .. } => t.clone(),
        }
    }

    fn region(&self) -> Option<Rect> {
        match self {
            Self::AwaitingFrame(_) => None,
            Self::Ready { region, .. } => *region,
        }
    }
}

#[derive(Clone)]
struct TurnCancel {
    is_cancelled_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    rx: tokio::sync::watch::Receiver<bool>,
}

impl TurnCancel {
    fn is_cancelled(&self) -> bool {
        (self.is_cancelled_fn)() || *self.rx.borrow()
    }

    async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut rx = self.rx.clone();
        if *rx.borrow_and_update() || (self.is_cancelled_fn)() {
            return;
        }
        let _ = rx.changed().await;
    }
}

#[derive(Clone)]
pub struct CuaServer {
    backend: Arc<dyn Backend>,
    lazy: Option<Arc<crate::lazy_private::LazyPrivateBackend>>,
    lazy_signals: Option<Arc<tokio::sync::Mutex<LazySignalState>>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    policy: Arc<Mutex<SessionPolicy>>,
    screen: Arc<Mutex<Screen>>,
    endpoint_state: Arc<Mutex<EndpointState>>,
    active_pin_id: Option<(u64, u64)>,
    missing_cuad_error: Option<String>,
    indeterminate_private_error: Option<(std::path::PathBuf, String)>,
    batch_failure_meta: Arc<Mutex<Option<usize>>>,
    frame_published_in_turn: Option<Arc<std::sync::atomic::AtomicBool>>,
    turn_cancel: Option<TurnCancel>,
    dispatch: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "atspi")]
    ui: Arc<tokio::sync::Mutex<Option<atspi::Ui>>>,
    hand: Arc<tokio::sync::Mutex<Option<(Instant, Handedness)>>>,
    left_button: Arc<tokio::sync::Mutex<LeftButtonState>>,
    shutdown_signaled: Arc<std::sync::atomic::AtomicBool>,
    max_side: u32,
    tool_router: ToolRouter<Self>,
}

fn err(e: anyhow::Error) -> ErrorData {
    ErrorData::internal_error(format!("{e:#}"), None)
}

fn bad(msg: impl Into<String>) -> ErrorData {
    ErrorData::invalid_params(msg.into(), None)
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotParams {
    #[schemars(description = "Wait for the selected view to settle before capturing")]
    pub settle: Option<bool>,
    #[schemars(description = "Longest side in pixels, up to 2576")]
    pub max_side: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ZoomParams {
    #[schemars(description = "[x0, y0, x1, y1] in screenshot pixels, end exclusive")]
    pub region: [i32; 4],
    #[schemars(description = "Longest side in pixels, up to 2576")]
    pub max_side: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TypeParams {
    #[schemars(description = "Literal text to type")]
    pub text: String,
    pub settle: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HoldKeyParams {
    #[schemars(description = "xdotool-style key or chord to hold")]
    pub text: String,
    #[schemars(description = "Seconds to hold, 0-100")]
    pub duration: f32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitParams {
    #[schemars(description = "Seconds to wait, 0-100")]
    pub duration: f32,
    #[schemars(description = "Longest side in pixels, up to 2576")]
    pub max_side: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwitchDisplayParams {
    #[schemars(
        description = "Connector name as `doctor` lists it (\"DP-2\", \"HDMI-A-1\"), \"primary\", or \"all\" for the whole desktop again"
    )]
    pub display: String,
    #[schemars(description = "Longest side in pixels, up to 2576")]
    pub max_side: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct BatchParams<T> {
    #[schemars(description = "Executed in order. End with a screenshot to see the result")]
    pub actions: Vec<T>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaitStableParams {
    #[schemars(description = "[x, y, width, height] in screenshot pixels")]
    pub region: Option<[i32; 4]>,
    #[schemars(description = "How long the region must stay unchanged, default 600 ms")]
    pub quiet_ms: Option<u32>,
    #[schemars(description = "Give up after this long, default 8000 ms")]
    pub timeout_ms: Option<u32>,
    #[schemars(
        range(min = 0.0, max = 1.0),
        description = "Fraction of pixels allowed to differ between samples, default 0.002"
    )]
    pub threshold: Option<f32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WaitChangeParams {
    #[schemars(description = "[x, y, width, height] in screenshot pixels")]
    pub region: Option<[i32; 4]>,
    #[schemars(description = "Give up after this long, default 8000 ms")]
    pub timeout_ms: Option<u32>,
    #[schemars(
        range(min = 0.0, max = 1.0),
        description = "Fraction of pixels that must differ from the starting frame, default 0.01"
    )]
    pub threshold: Option<f32>,
}

fn modifiers(text: &Option<String>) -> Vec<String> {
    match text.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => vec![t.to_string()],
        _ => vec![],
    }
}

fn ok() -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::success(vec![Content::text("OK")]))
}

fn guard_req(requires_guard: bool, layout_rev: u64, req: Request) -> Request {
    if requires_guard || layout_rev != 0 {
        Request::Guarded { layout_rev, action: Box::new(req) }
    } else {
        req
    }
}

impl CuaServer {
    fn view(&self) -> Result<View, ErrorData> {
        match &*self.screen.lock().unwrap() {
            Screen::Ready { view, .. } => Ok(*view),
            Screen::AwaitingFrame(_) => Err(bad("take a screenshot before sending coordinates")),
        }
    }

    fn keyboard_layout_rev(&self) -> Result<u64, ErrorData> {
        if self.backend.requires_layout_guard() {
            Ok(self.view()?.layout_rev)
        } else {
            Ok(self.view().ok().map_or(0, |v| v.layout_rev))
        }
    }

    fn guard(&self, layout_rev: u64, req: Request) -> Request {
        guard_req(self.backend.requires_layout_guard(), layout_rev, req)
    }

    fn region_xywh(&self, region: Option<[i32; 4]>) -> Result<Option<Rect>, ErrorData> {
        region.map(|r| self.view()?.crop(r)).transpose()
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn Backend) -> anyhow::Result<T> + Send + 'static,
    ) -> Result<T, ErrorData> {
        self.check_not_cancelled()?;
        self.check_cuad_available()?;
        let backend = self.backend.clone();
        let cancel = self.turn_cancel.clone();
        tokio::task::spawn_blocking(move || {
            if cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
                return Err(ErrorData::internal_error("request cancelled", None));
            }
            f(&*backend).map_err(err)
        })
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
    }

    fn check_cuad_available(&self) -> Result<(), ErrorData> {
        if let Some(msg) = &self.missing_cuad_error {
            return Err(ErrorData::internal_error(msg.clone(), None));
        }
        Ok(())
    }

    fn is_turn_cancelled(&self) -> bool {
        self.turn_cancel.as_ref().is_some_and(TurnCancel::is_cancelled)
    }

    fn check_not_cancelled(&self) -> Result<(), ErrorData> {
        if self.is_turn_cancelled() {
            return Err(ErrorData::internal_error("request cancelled", None));
        }
        Ok(())
    }

    async fn sleep_cancellable(&self, duration: Duration) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        if let Some(cancel) = &self.turn_cancel {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(ErrorData::internal_error("request cancelled", None)),
                _ = tokio::time::sleep(duration) => {
                    self.check_not_cancelled()?;
                    Ok(())
                }
            }
        } else {
            tokio::time::sleep(duration).await;
            Ok(())
        }
    }

    fn mark_frame_ready(&self, target: DisplayTarget, region: Option<Rect>, view: View) {
        *self.screen.lock().unwrap() = Screen::Ready { target, region, view };
        if let Some(flag) = &self.frame_published_in_turn {
            flag.store(true, std::sync::atomic::Ordering::Release);
        } else {
            self.endpoint_state.lock().unwrap().needs_frame_after_turnover = false;
        }
    }

    fn invalidate_screen(&self) {
        let mut scr = self.screen.lock().unwrap();
        let t = scr.target();
        *scr = Screen::AwaitingFrame(t);
    }

    async fn cursor_scanout(&self) -> Result<(i32, i32), ErrorData> {
        let reply = self.blocking(|c| c.call(&Request::Cursor)).await?;
        let c: CursorInfo = reply.data().map_err(err)?;
        Ok((c.x + c.hot_x, c.y + c.hot_y))
    }

    async fn resolve_display_region(&self, target: &DisplayTarget) -> Result<(Option<Rect>, u64), ErrorData> {
        self.check_cuad_available()?;
        if *target == DisplayTarget::All {
            return Ok((None, 0));
        }
        let status: Status = self.blocking(|c| c.call(&Request::Status)?.data()).await?;
        let placed: Vec<_> = status.displays.iter().filter(|d| d.desktop.is_some()).collect();
        let region = match target {
            DisplayTarget::All => None,
            DisplayTarget::Primary => {
                placed
                    .iter()
                    .find(|d| d.primary)
                    .or_else(|| placed.iter().find(|d| (d.scale - 1.0).abs() < 1e-3))
                    .or(placed.first())
                    .ok_or_else(|| bad("no display is placed"))?
                    .desktop
            }
            DisplayTarget::Connector(want) => {
                let normalize = |name: &str| name.to_ascii_uppercase().replace("HDMI-A-", "HDMI-");
                let key = normalize(want);
                placed
                    .iter()
                    .find(|d| normalize(&d.name) == key)
                    .ok_or_else(|| {
                        let names = placed.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ");
                        bad(format!("no placed display named {want}; available: {names}, primary, all"))
                    })?
                    .desktop
            }
        };
        Ok((region, status.layout_rev))
    }

    async fn shot_full_side(&self, max_side: Option<u32>) -> Result<Content, ErrorData> {
        let side = max_side.unwrap_or(self.max_side);
        let state = self.screen.lock().unwrap().clone();
        match state {
            Screen::AwaitingFrame(target) => self.refresh_target(target, side).await,
            Screen::Ready { target: DisplayTarget::All, .. } => {
                self.refresh_target(DisplayTarget::All, side).await
            }
            Screen::Ready { target, region, view } => {
                *self.screen.lock().unwrap() = Screen::AwaitingFrame(target.clone());
                let (image, next_view) = self.capture(region, side).await?;
                if view.layout_rev != 0 && next_view.layout_rev != view.layout_rev {
                    return self.refresh_target(target, side).await;
                }
                self.mark_frame_ready(target, region, next_view);
                Ok(image)
            }
        }
    }

    async fn shot_full(&self) -> Result<Content, ErrorData> {
        self.shot_full_side(self.view().ok().map(|v| v.max_side)).await
    }

    async fn refresh_target(&self, target: DisplayTarget, side: u32) -> Result<Content, ErrorData> {
        *self.screen.lock().unwrap() = Screen::AwaitingFrame(target.clone());
        let (region, status_rev) = self.resolve_display_region(&target).await?;
        if target != DisplayTarget::All && self.backend.requires_layout_guard() && status_rev == 0 {
            return Err(ErrorData::internal_error(
                "cannot verify display layout from status (layout_rev=0), retry switch_display",
                None,
            ));
        }
        let (image, view) = self.capture(region, side).await?;
        if status_rev != 0 && view.layout_rev != status_rev {
            return Err(ErrorData::internal_error(
                "display layout changed while selecting display, retry",
                None,
            ));
        }
        self.mark_frame_ready(target, region, view);
        Ok(image)
    }

    async fn capture(&self, region: Option<Rect>, side: u32) -> Result<(Content, View), ErrorData> {
        self.check_cuad_available()?;
        let max_side = side.clamp(16, MAX_IMAGE_SIDE);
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
        if self.backend.requires_layout_guard() && info.layout_rev == 0 {
            return Err(ErrorData::internal_error(
                "cannot verify display layout (layout_rev=0), take another screenshot",
                None,
            ));
        }
        if info.width == 0
            || info.height == 0
            || info.width > info.source_width
            || info.height > info.source_height
        {
            return Err(bad("invalid screenshot dimensions"));
        }
        let view = View {
            source: Rect {
                x: info.origin_x,
                y: info.origin_y,
                width: info.source_width,
                height: info.source_height,
            },
            image_size: (info.width, info.height),
            max_side,
            layout_rev: info.layout_rev,
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(&reply.payload);
        Ok((Content::image(b64, info.mime), view))
    }

    fn changed_ratio(a: &image::RgbaImage, b: &image::RgbaImage) -> f32 {
        if a.dimensions() != b.dimensions() || a.is_empty() {
            return 1.0;
        }
        let changed = a
            .pixels()
            .zip(b.pixels())
            .filter(|(p, q)| (0..3).map(|i| u16::from(p[i].abs_diff(q[i]))).sum::<u16>() > 48)
            .count();
        changed as f32 / (a.len() / 4) as f32
    }

    async fn wait_pixels(
        &self,
        region: Option<Rect>,
        until: Until,
        timeout: u32,
        threshold: f32,
    ) -> Result<(bool, f32, f32), ErrorData> {
        self.check_not_cancelled()?;
        if !(0.0..=1.0).contains(&threshold) {
            return Err(bad("threshold must be a fraction from 0 to 1"));
        }
        let region = region.or(self.screen.lock().unwrap().region());
        let timeout = Duration::from_millis(timeout.into());
        let start = Instant::now();
        let mut base = self.blocking(move |c| c.sample(region)).await?;
        let mut quiet = Instant::now();
        loop {
            self.check_not_cancelled()?;
            let sleep_for = Duration::from_millis(120).min(timeout.saturating_sub(start.elapsed()));
            self.sleep_cancellable(sleep_for).await?;
            let next = self.blocking(move |c| c.sample(region)).await?;
            let ratio = Self::changed_ratio(&base, &next);
            let matched = match until {
                Until::Changed => ratio >= threshold,
                Until::Stable(ms) => {
                    if ratio > threshold {
                        quiet = Instant::now();
                    }
                    base = next;
                    quiet.elapsed() >= Duration::from_millis(ms.into())
                }
            };
            let elapsed = start.elapsed();
            if matched || elapsed >= timeout {
                self.check_not_cancelled()?;
                return Ok((matched, elapsed.as_secs_f32(), ratio));
            }
        }
    }

    async fn done(&self, settle: bool) -> Result<CallToolResult, ErrorData> {
        if !settle {
            return ok();
        }
        let (stable, secs, _) = self.wait_pixels(None, Until::Stable(600), 8000, 0.002).await?;
        Ok(CallToolResult::success(vec![
            Content::text(if stable {
                format!("OK; screen settled after {secs:.1}s")
            } else {
                format!("OK; screen still changing after {secs:.1}s")
            }),
            self.shot_full().await?,
        ]))
    }

    async fn resolved_policy(&self) -> SessionPolicy {
        let current = self.policy.lock().unwrap().clone();
        if matches!(current.scope, kmscua_desktop::session::SeatScope::BackendOwned) {
            return current;
        }
        if let Ok(fresh) = self.blocking(|b| Ok(SessionPolicy::resolve(b))).await {
            if fresh != current {
                *self.policy.lock().unwrap() = fresh.clone();
                *self.hand.lock().await = None;
                #[cfg(feature = "atspi")]
                if !fresh.allow_ambient_dbus {
                    *self.ui.lock().await = None;
                }
            }
            return fresh;
        }
        current
    }

    async fn detect_hand(&self) -> Handedness {
        let policy = self.resolved_policy().await;
        policy.detect_handedness(&*self.backend).await
    }

    async fn physical(&self, logical: Button) -> Button {
        let policy = self.resolved_policy().await;
        let cached = {
            let hand = self.hand.lock().await;
            hand.as_ref().and_then(|(at, h)| (at.elapsed() < HANDEDNESS_TTL).then(|| h.clone()))
        };
        if let Some(h) = cached {
            return h.physical(logical);
        }
        let h = policy.detect_handedness(&*self.backend).await;
        let mut hand = self.hand.lock().await;
        if hand.as_ref().map(|(_, old)| old.swapped) != Some(h.swapped) {
            log::info!("buttons {}: {}", if h.swapped { "swapped" } else { "normal" }, h.source);
        }
        let phys = h.physical(logical);
        *hand = Some((Instant::now(), h));
        phys
    }

    async fn do_click(
        &self,
        (x, y): (i32, i32),
        layout_rev: u64,
        button: Button,
        count: u32,
        text: &Option<String>,
    ) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        let button = self.physical(button).await;
        self.check_not_cancelled()?;
        let req = self.guard(layout_rev, Request::Click { x, y, button, count, modifiers: modifiers(text) });
        self.blocking(move |c| c.call(&req)).await.map(|_| ())
    }

    async fn do_move(&self, (x, y): (i32, i32), layout_rev: u64) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        let req = self.guard(layout_rev, Request::PointerMove { x, y });
        self.blocking(move |c| c.call(&req)).await.map(|_| ())
    }

    async fn do_drag(
        &self,
        (fx, fy): (i32, i32),
        (tx, ty): (i32, i32),
        layout_rev: u64,
        text: &Option<String>,
    ) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        let m = modifiers(text);
        let button = self.physical(Button::Left).await;
        self.check_not_cancelled()?;
        let req = self.guard(
            layout_rev,
            Request::Drag { from_x: fx, from_y: fy, to_x: tx, to_y: ty, button, steps: 16, modifiers: m },
        );
        self.blocking(move |c| c.call(&req)).await.map(|_| ())
    }

    async fn do_key(&self, text: &str, repeat: u32, layout_rev: u64) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        let combo = text.to_string();
        let n = repeat.clamp(1, 100);
        let requires_guard = self.backend.requires_layout_guard();
        let cancel = self.turn_cancel.clone();
        self.blocking(move |c| {
            for _ in 0..n {
                if cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
                    anyhow::bail!("request cancelled");
                }
                let req =
                    guard_req(requires_guard, layout_rev, Request::KeyCombo { keys: vec![combo.clone()] });
                c.call(&req)?;
            }
            Ok(())
        })
        .await
    }

    async fn do_hold_key(&self, text: &str, duration: f32, layout_rev: u64) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        let secs = duration.clamp(0.0, 100.0);
        let req = self.guard(layout_rev, Request::KeyHold { keys: vec![text.to_string()], seconds: secs });
        self.blocking(move |c| c.call_timeout(&req, Duration::from_secs_f32(secs + 20.0))).await.map(|_| ())
    }

    async fn do_type(&self, text: &str, layout_rev: u64) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        let t = text.to_string();
        let cancel = self.turn_cancel.clone();
        self.blocking(move |c| {
            kmscua_desktop::type_text_guarded_cancellable(c, &t, layout_rev, || {
                cancel.as_ref().is_some_and(TurnCancel::is_cancelled)
            })
        })
        .await
    }

    async fn do_cursor_position(&self) -> Result<String, ErrorData> {
        self.sleep_cancellable(Duration::from_millis(60)).await?;
        let (x, y) = self.cursor_scanout().await?;
        let v = self.view()?;
        let r = v.source;
        let (w, h) = v.image_size;
        Ok(format!(
            "X={}, Y={}",
            ((x - r.x) as f64 * f64::from(w) / f64::from(r.width)).round() as i32,
            ((y - r.y) as f64 * f64::from(h) / f64::from(r.height)).round() as i32
        ))
    }

    async fn do_zoom(&self, region: [i32; 4], max_side: Option<u32>) -> Result<Content, ErrorData> {
        let [x0, y0, x1, y1] = region;
        let view = self.view()?;
        let rect = view.crop([x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)])?;
        let (image, zoomed) = match self.capture(Some(rect), max_side.unwrap_or(MAX_IMAGE_SIDE)).await {
            Ok(pair) => pair,
            Err(e) => {
                if self.backend.requires_layout_guard() {
                    self.invalidate_screen();
                }
                return Err(e);
            }
        };
        if view.layout_rev != 0 && zoomed.layout_rev != view.layout_rev {
            self.invalidate_screen();
            return Err(ErrorData::internal_error(
                "display layout changed since observation, take another screenshot",
                None,
            ));
        }
        Ok(image)
    }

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

    #[cfg(test)]
    pub(crate) async fn shutdown_cleanup(&self) -> anyhow::Result<()> {
        self.shutdown_signaled.store(true, std::sync::atomic::Ordering::Release);
        pin::cleanup_left_button(&self.left_button).await
    }
}

#[tool_router]
impl CuaServer {
    #[cfg(test)]
    pub fn new(backend: Arc<dyn Backend>, max_side: u32) -> Self {
        let policy = SessionPolicy::resolve(&*backend);
        Self::new_with_policy(backend, policy, max_side)
    }

    pub fn new_with_policy(backend: Arc<dyn Backend>, policy: SessionPolicy, max_side: u32) -> Self {
        Self::build_server(backend, None, false, policy, max_side)
    }

    pub fn new_lazy(
        lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
        policy: SessionPolicy,
        max_side: u32,
        arm_os_signals: bool,
    ) -> Self {
        let backend: Arc<dyn Backend> = lazy.clone();
        Self::build_server(backend, Some(lazy), arm_os_signals, policy, max_side)
    }

    fn build_server(
        backend: Arc<dyn Backend>,
        lazy: Option<Arc<crate::lazy_private::LazyPrivateBackend>>,
        arm_os_signals: bool,
        policy: SessionPolicy,
        max_side: u32,
    ) -> Self {
        let mut tool_router = Self::actions(backend.supports_pen());
        if !backend.supports_holds() {
            for name in ["hold_key", "left_mouse_down", "left_mouse_up"] {
                tool_router.remove_route(name);
            }
        }
        if lazy.is_some() {
            if let Some(doc_route) = tool_router.map.get_mut("doctor") {
                doc_route.attr.description = Some(LAZY_DOCTOR_DESCRIPTION.into());
            }
        }
        let endpoint_state = Arc::new(Mutex::new(EndpointState::new(backend.endpoint())));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let lazy_signals = (lazy.is_some() && arm_os_signals)
            .then(|| Arc::new(tokio::sync::Mutex::new(LazySignalState::Unarmed)));
        Self {
            backend,
            lazy,
            lazy_signals,
            shutdown_tx,
            shutdown_rx,
            policy: Arc::new(Mutex::new(policy)),
            screen: Arc::new(Mutex::new(Screen::AwaitingFrame(DisplayTarget::All))),
            endpoint_state,
            active_pin_id: None,
            missing_cuad_error: None,
            indeterminate_private_error: None,
            batch_failure_meta: Arc::new(Mutex::new(None)),
            frame_published_in_turn: None,
            turn_cancel: None,
            dispatch: Arc::default(),
            #[cfg(feature = "atspi")]
            ui: Arc::new(tokio::sync::Mutex::new(None)),
            hand: Arc::new(tokio::sync::Mutex::new(None)),
            left_button: Arc::new(tokio::sync::Mutex::new(LeftButtonState::default())),
            shutdown_signaled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_side,
            tool_router,
        }
    }

    #[tool(
        name = "screenshot",
        description = "Capture the selected desktop. Coordinates refer to this image until the next full screenshot."
    )]
    async fn screenshot(
        &self,
        Parameters(p): Parameters<ScreenshotParams>,
    ) -> Result<CallToolResult, ErrorData> {
        if p.settle.unwrap_or(false) {
            let _ = self.wait_pixels(None, Until::Stable(600), 8000, 0.002).await?;
        }
        let max_side = p.max_side.or(Some(self.max_side));
        let image = self.shot_full_side(max_side).await?;
        let mut content = vec![image];
        if let Some(lazy) = &self.lazy {
            let backend = self.backend.clone();
            let count = tokio::task::spawn_blocking(move || backend.window_count()).await.ok().flatten();
            self.check_not_cancelled()?;
            if count == Some(0) {
                if let Some(hint) = lazy.empty_screen_hint_for_pin(self.active_pin_id) {
                    content.push(Content::text(hint));
                }
            }
        } else if matches!(self.backend.endpoint(), Endpoint::Private { .. }) {
            let backend = self.backend.clone();
            let count = tokio::task::spawn_blocking(move || backend.window_count()).await.ok().flatten();
            self.check_not_cancelled()?;
            if count == Some(0) {
                content.push(Content::text(EMPTY_PRIVATE_DESKTOP_HINT));
            }
        }
        Ok(CallToolResult::success(content))
    }

    #[tool(
        name = "zoom",
        description = "Magnify a region [x0, y0, x1, y1] of the last screenshot at up to 2576 px (or `max_side`), to read small text or fine detail. Coordinates you pass to other tools still refer to the full-screen screenshot, never the zoomed image."
    )]
    async fn zoom(&self, Parameters(p): Parameters<ZoomParams>) -> Result<CallToolResult, ErrorData> {
        Ok(CallToolResult::success(vec![self.do_zoom(p.region, p.max_side).await?]))
    }

    #[tool(
        name = "pen_stroke",
        description = "Draw one continuous stylus stroke in screenshot pixels. Try points=[[100,200,0.3],[180,140,1],[260,200,0.3]], smooth=true for a tapered arc. Pressure and tilt interpolate. Use computer_batch for separate strokes or settle=true for a screenshot."
    )]
    async fn pen_stroke(
        &self,
        Parameters(p): Parameters<PenStrokeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.do_pen_stroke(&p.points, &p.style, p.smooth, p.duration, &p.text).await?;
        self.done(p.settle.unwrap_or(false)).await
    }

    #[tool(
        name = "left_mouse_down",
        description = "Press and hold the left mouse button at the current cursor position. Pair with left_mouse_up."
    )]
    async fn left_mouse_down(&self) -> Result<CallToolResult, ErrorData> {
        self.do_button(Button::Left, true).await?;
        self.done(false).await
    }

    #[tool(name = "left_mouse_up", description = "Release the left mouse button.")]
    async fn left_mouse_up(&self) -> Result<CallToolResult, ErrorData> {
        self.do_button(Button::Left, false).await?;
        self.done(false).await
    }

    #[tool(
        name = "cursor_position",
        description = "Get the current cursor position in the last screenshot's pixels."
    )]
    async fn cursor_position(&self) -> Result<CallToolResult, ErrorData> {
        Ok(CallToolResult::success(vec![Content::text(self.do_cursor_position().await?)]))
    }

    #[tool(
        name = "hold_key",
        description = "Hold a key or chord down for `duration` seconds, then release it."
    )]
    async fn hold_key(&self, Parameters(p): Parameters<HoldKeyParams>) -> Result<CallToolResult, ErrorData> {
        let layout_rev = self.keyboard_layout_rev()?;
        self.do_hold_key(&p.text, p.duration, layout_rev).await?;
        self.done(false).await
    }

    #[tool(name = "wait", description = "Wait for `duration` seconds, then take a screenshot.")]
    async fn wait(&self, Parameters(p): Parameters<WaitParams>) -> Result<CallToolResult, ErrorData> {
        let secs = p.duration.clamp(0.0, 100.0);
        self.sleep_cancellable(Duration::from_secs_f32(secs)).await?;
        let max_side = p.max_side.or(Some(self.max_side));
        Ok(CallToolResult::success(vec![self.shot_full_side(max_side).await?]))
    }

    #[tool(
        name = "switch_display",
        description = "Restrict screenshots to one monitor (by connector name as doctor lists them, or \"primary\"), or pass \"all\" to see the whole desktop again. Returns a screenshot of the selection at up to 2576 px (or `max_side`); coordinates you pass afterwards are pixels of that screenshot. Use it when a window lives on a side monitor that is small in the full-desktop view."
    )]
    async fn switch_display(
        &self,
        Parameters(p): Parameters<SwitchDisplayParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let want = p.display.trim();
        let target = if want.eq_ignore_ascii_case("all") {
            DisplayTarget::All
        } else if want.eq_ignore_ascii_case("primary") {
            DisplayTarget::Primary
        } else {
            DisplayTarget::Connector(want.to_owned())
        };
        let frame = self.refresh_target(target, p.max_side.unwrap_or(self.max_side)).await?;
        Ok(CallToolResult::success(vec![frame]))
    }

    #[tool(
        name = "wait_for_stable",
        description = "Block until the screen (or a region) has stopped changing for quiet_ms, then take a screenshot. Use after an action that triggers loading or animation instead of guessing a wait. Reports whether it settled or timed out."
    )]
    async fn wait_for_stable(
        &self,
        Parameters(p): Parameters<WaitStableParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let region = self.region_xywh(p.region)?;
        let (stable, secs, ratio) = self
            .wait_pixels(
                region,
                Until::Stable(p.quiet_ms.unwrap_or(600)),
                p.timeout_ms.unwrap_or(8000),
                p.threshold.unwrap_or(0.002),
            )
            .await?;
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
    async fn wait_for_change(
        &self,
        Parameters(p): Parameters<WaitChangeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let region = self.region_xywh(p.region)?;
        let (changed, secs, ratio) = self
            .wait_pixels(region, Until::Changed, p.timeout_ms.unwrap_or(8000), p.threshold.unwrap_or(0.01))
            .await?;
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
        name = "get_focused",
        description = "Read keyboard focus and accessible text where available. Check the screenshot for apps without accessibility support."
    )]
    async fn get_focused(&self) -> Result<CallToolResult, ErrorData> {
        let policy = self.resolved_policy().await;
        let text = match self.blocking(move |b| policy.focused_without_atspi(b).transpose()).await? {
            Some(t) => t,
            None => self.atspi_focused().await?,
        };
        Ok(CallToolResult::success(vec![Content::text(text)]))
    }

    #[tool(
        name = "doctor",
        description = "Report whether capture, input and clipboard paste are available and why not."
    )]
    async fn doctor(&self) -> Result<CallToolResult, ErrorData> {
        let h = self.detect_hand().await;
        *self.hand.lock().await = Some((Instant::now(), h.clone()));
        if let Some((ref dir, ref detail)) = self.indeterminate_private_error {
            let d = if let Some(ref lazy) = self.lazy {
                lazy.current_indeterminate_doctor(detail, Some(h))
            } else {
                let info = self.backend.backend_info();
                let report = serde_json::json!({
                    "backend": info.id,
                    "tier": info.tier.as_u8(),
                    "client_build": env!("KMSCUA_BUILD"),
                    "private_dir": dir.to_str(),
                    "daemon": null,
                    "daemon_error": detail,
                    "focus": null,
                    "can_screenshot": false,
                    "can_input": false,
                    "can_pen": false,
                    "can_paste_unicode": false,
                    "buttons": Some(h),
                    "notes": [format!("private desktop unavailable at {}: {detail}", dir.display())],
                });
                serde_json::to_string_pretty(&report).unwrap_or_default()
            };
            return Ok(CallToolResult::success(vec![Content::text(d)]));
        }
        let d = self.blocking(move |c| Ok(c.doctor(Some(h)))).await?;
        Ok(CallToolResult::success(vec![Content::text(d)]))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CuaServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let ct = context.ct.clone();
        let _turn = tokio::select! {
            biased;
            _ = ct.cancelled() => return Err(ErrorData::internal_error("request cancelled", None)),
            guard = self.dispatch.lock() => guard,
        };
        if ct.is_cancelled() {
            return Err(ErrorData::internal_error("request cancelled", None));
        }
        if self.shutdown_signaled.load(std::sync::atomic::Ordering::Acquire) || *self.shutdown_rx.borrow() {
            return Err(ErrorData::internal_error("server shutting down", None));
        }

        // Only recognized tools may materialize a lazy private desktop.
        let tool_name = request.name.as_ref().to_owned();
        if let Some(lazy) = &self.lazy {
            if self.tool_router.map.contains_key(tool_name.as_str()) {
                if let Err(sig_err) = self.ensure_lazy_signals_armed().await {
                    return if ct.is_cancelled() {
                        Err(ErrorData::internal_error("request cancelled", None))
                    } else {
                        self.drain_notice_into(Err(sig_err))
                    };
                }
                if ct.is_cancelled() {
                    return Err(ErrorData::internal_error("request cancelled", None));
                }
                if self.shutdown_signaled.load(std::sync::atomic::Ordering::Acquire)
                    || *self.shutdown_rx.borrow()
                {
                    return Err(ErrorData::internal_error("server shutting down", None));
                }
                let ct_check = ct.clone();
                let ct_wait = ct.clone();
                if let Err(adm_err) = lazy
                    .ensure_started(
                        tool_name.as_str(),
                        move || ct_check.is_cancelled(),
                        async move { ct_wait.cancelled().await },
                        &self.shutdown_rx,
                        |desktop| self.commit_lazy_endpoint(desktop),
                    )
                    .await
                {
                    return if ct.is_cancelled() {
                        Err(ErrorData::internal_error("request cancelled", None))
                    } else {
                        self.drain_notice_into(Err(adm_err))
                    };
                }
            }
        }

        let frame_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pre_turn_needed_frame = self.endpoint_state.lock().unwrap().needs_frame_after_turnover;
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(ct.is_cancelled());
        let ct_fn = ct.clone();
        let turn_cancel =
            TurnCancel { is_cancelled_fn: Arc::new(move || ct_fn.is_cancelled()), rx: cancel_rx };

        struct TurnCancelGuard<'a> {
            server: &'a CuaServer,
            frame_published: Arc<std::sync::atomic::AtomicBool>,
            needed_frame_at_start: bool,
            completed: bool,
        }
        impl Drop for TurnCancelGuard<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    let published = self.frame_published.load(std::sync::atomic::Ordering::Acquire);
                    let must_require_frame = {
                        let mut ep = self.server.endpoint_state.lock().unwrap();
                        if self.needed_frame_at_start || ep.pending_notice.is_some() {
                            ep.needs_frame_after_turnover = true;
                        }
                        ep.needs_frame_after_turnover
                    };
                    if published || must_require_frame {
                        self.server.invalidate_screen();
                    }
                }
            }
        }

        let mut guard = TurnCancelGuard {
            server: self,
            frame_published: frame_flag.clone(),
            needed_frame_at_start: pre_turn_needed_frame,
            completed: false,
        };
        let (turn_server, entry_pin_id) =
            self.prepare_turn(request.name.as_ref(), frame_flag.clone(), turn_cancel).await;
        guard.needed_frame_at_start |= self.endpoint_state.lock().unwrap().needs_frame_after_turnover;
        if ct.is_cancelled() {
            let _ = cancel_tx.send(true);
            return Err(ErrorData::internal_error("request cancelled", None));
        }

        let call = rmcp::handler::server::tool::ToolCallContext::new(&turn_server, request, context);
        let mut raw_result = {
            let ct_watch = ct.clone();
            let watch_fut = async {
                ct_watch.cancelled().await;
                let _ = cancel_tx.send(true);
                std::future::pending::<()>().await
            };
            tokio::select! {
                biased;
                res = turn_server.tool_router.call(call) => res,
                _ = watch_fut => unreachable!(),
            }
        };

        let mut pin_loss = self.finish_turn_observation(entry_pin_id).await;
        if ct.is_cancelled() {
            return Err(ErrorData::internal_error("request cancelled", None));
        }
        if pin_loss.is_none() {
            if let (Some(lazy), Some(ep_id)) = (&self.lazy, entry_pin_id) {
                if !lazy.is_committed_pin_still_live_fast(ep_id) {
                    self.invalidate_screen();
                    lazy.retire_failed("private desktop exited during request");
                    pin_loss = Some("private desktop exited during request".to_owned());
                }
            }
        }
        if let Some(loss_msg) = pin_loss {
            let batch_idx = *turn_server.batch_failure_meta.lock().unwrap();
            raw_result = self.scrub_pin_loss_result(&tool_name, raw_result, loss_msg, batch_idx).await;
        }
        if frame_flag.load(std::sync::atomic::Ordering::Acquire)
            && matches!(&*self.screen.lock().unwrap(), Screen::Ready { .. })
        {
            self.endpoint_state.lock().unwrap().needs_frame_after_turnover = false;
        }
        let final_result = self.drain_notice_into(raw_result);
        guard.completed = true;
        final_result
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(DEFAULT_NAME, env!("KMSCUA_BUILD")))
            .with_instructions(DEFAULT_INSTRUCTIONS)
    }
}
