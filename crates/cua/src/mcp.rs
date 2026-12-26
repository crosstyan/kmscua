use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use kmscua::{Button, CursorInfo, ImageFormat, Rect, Request, ScreenshotInfo, Status};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, Content, Implementation, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router, ErrorData, ServerHandler, ServiceExt,
};
use schemars::JsonSchema;
use serde::Deserialize;

#[cfg(feature = "atspi")]
use kmscua_desktop::atspi;
use kmscua_desktop::{
    backend::{inspect_private_socket_pin, open_cuad_socket_pin, Endpoint, PrivatePinStatus},
    handedness::Handedness,
    session::SessionPolicy,
    Backend,
};

mod pen;
mod sky;
use pen::{PenStrokeParams, PenStyle};

const MAX_IMAGE_SIDE: u32 = 2576;
const HANDEDNESS_TTL: Duration = Duration::from_secs(5);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinCheck {
    Matching,
    Missing,
    Replaced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingNotice {
    CuadReplaced,
    PrivateReplaced,
}

struct EndpointState {
    endpoint: Endpoint,
    pin: Option<(Arc<std::fs::File>, (u64, u64))>,
    reset_complete_for: Option<(u64, u64)>,
    private_notified: bool,
    pending_notice: Option<PendingNotice>,
    needs_frame_after_turnover: bool,
}

impl EndpointState {
    fn new(endpoint: Endpoint) -> Self {
        use std::os::unix::fs::MetadataExt;
        let pin = match &endpoint {
            Endpoint::Untracked => None,
            Endpoint::Private { original_pin, .. } => {
                original_pin.metadata().ok().map(|m| (original_pin.clone(), (m.dev(), m.ino())))
            }
            Endpoint::Cuad { path } => open_cuad_socket_pin(path).ok(),
        };
        let reset_complete_for = pin.as_ref().map(|(_, id)| *id);
        Self {
            endpoint,
            pin,
            reset_complete_for,
            private_notified: false,
            pending_notice: None,
            needs_frame_after_turnover: false,
        }
    }

    fn from_pinned_private(endpoint: Endpoint, pin_id: (u64, u64)) -> anyhow::Result<Self> {
        let pin = match &endpoint {
            Endpoint::Private { original_pin, .. } => Some((original_pin.clone(), pin_id)),
            _ => anyhow::bail!("expected private endpoint at lazy commit"),
        };
        Ok(Self {
            endpoint,
            pin,
            reset_complete_for: Some(pin_id),
            private_notified: false,
            pending_notice: None,
            needs_frame_after_turnover: false,
        })
    }
}

#[derive(Clone)]
struct HeldButton {
    button: Button,
    backend: Arc<dyn Backend>,
    pin_id: Option<(u64, u64)>,
    press_id: u64,
}

#[derive(Default)]
struct LeftButtonState {
    closing: bool,
    held: Option<HeldButton>,
    stale_after_turnover: bool,
    next_press_id: u64,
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

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct SpawnedButtonBarrier {
    pub entered: Arc<tokio::sync::Notify>,
    pub resume: Arc<tokio::sync::Notify>,
}

const BUTTON_CALL_TIMEOUT: Duration = Duration::from_secs(1);
const CLEANUP_BUTTON_TIMEOUT: Duration = Duration::from_millis(500);
const PRIVATE_REPLACED_NOTICE: &str = "Private desktop replaced. Reconnect MCP to the intended session.";
const CUAD_REPLACED_NEEDS_SHOT_NOTICE: &str = "cuad socket replaced. Use a fresh screenshot before input.";
const CUAD_REPLACED_NEW_SHOT_NOTICE: &str = "cuad socket replaced. Use the new screenshot for input.";
const EMPTY_PRIVATE_DESKTOP_HINT: &str =
    "No app windows on this private desktop yet. Start an app with private-desktop/control DIR run -- PROGRAM.";
const LAZY_DOCTOR_DESCRIPTION: &str =
    "Start the lazy private desktop if not yet running, and report capture, input, session directory and app launch prefix.";

enum LazySignalState {
    Unarmed,
    Arming { stop_tx: tokio::sync::watch::Sender<bool>, handle: Option<std::thread::JoinHandle<()>> },
    Armed { stop_tx: tokio::sync::watch::Sender<bool>, handle: Option<std::thread::JoinHandle<()>> },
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
    transport_guard: Option<Arc<LazyTransportGuard>>,
    waiting_on_dispatch: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    injected_pin_eio: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    spawned_button_barrier: Arc<Mutex<Option<SpawnedButtonBarrier>>>,
    #[cfg(test)]
    pub(crate) pre_observation_barrier: Arc<Mutex<Option<SpawnedButtonBarrier>>>,
    #[cfg(test)]
    pub(crate) last_raw_before_observation: Arc<Mutex<Option<String>>>,
    #[cfg(test)]
    pub(crate) post_observation_barrier: Arc<Mutex<Option<SpawnedButtonBarrier>>>,
    #[cfg(test)]
    pub(crate) partial_line_notify: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
    dispatch: Arc<tokio::sync::Mutex<()>>,
    #[cfg(feature = "atspi")]
    ui: Arc<tokio::sync::Mutex<Option<atspi::Ui>>>,
    hand: Arc<tokio::sync::Mutex<Option<(Instant, Handedness)>>>,
    left_button: Arc<tokio::sync::Mutex<LeftButtonState>>,
    shutdown_signaled: Arc<std::sync::atomic::AtomicBool>,
    max_side: u32,
    tool_router: ToolRouter<Self>,
}

const DEFAULT_NAME: &str = "kmscua";
const DEFAULT_INSTRUCTIONS: &str = "Start with screenshot. Use its pixels even after zoom. switch_display only crops the view. Check focus before typing. Use settle=true or end computer_batch with screenshot.";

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

pub(super) fn guard_req(requires_guard: bool, layout_rev: u64, req: Request) -> Request {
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

    pub(super) fn is_turn_cancelled(&self) -> bool {
        self.turn_cancel.as_ref().is_some_and(TurnCancel::is_cancelled)
    }

    pub(super) fn check_not_cancelled(&self) -> Result<(), ErrorData> {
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
            // Direct unit-test helper call outside `ServerHandler::call_tool`.
            self.endpoint_state.lock().unwrap().needs_frame_after_turnover = false;
        }
    }

    fn invalidate_screen(&self) {
        let mut scr = self.screen.lock().unwrap();
        let t = scr.target();
        *scr = Screen::AwaitingFrame(t);
    }

    async fn reset_after_cuad_turnover(&self, new_file: Arc<std::fs::File>, new_pin_id: (u64, u64)) {
        self.invalidate_screen();
        *self.policy.lock().unwrap() = SessionPolicy::from_status(None);
        *self.hand.lock().await = None;
        #[cfg(feature = "atspi")]
        {
            *self.ui.lock().await = None;
        }
        let mut lb = self.left_button.lock().await;
        if let Some(held) = &lb.held {
            if held.pin_id != Some(new_pin_id) {
                log::warn!(
                    "cuad socket replaced while {:?} mouse button was held; release on previous daemon unconfirmed",
                    held.button
                );
                lb.held = None;
            }
        }
        lb.stale_after_turnover = true;
        drop(lb);
        let mut ep = self.endpoint_state.lock().unwrap();
        ep.pin = Some((new_file, new_pin_id));
        ep.reset_complete_for = Some(new_pin_id);
    }

    fn inspect_turn_private_pin(
        &self,
        dir: &std::path::Path,
        dir_pin: &std::fs::File,
        orig_id: Option<(u64, u64)>,
    ) -> PrivatePinStatus {
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering;
            if self
                .injected_pin_eio
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok()
            {
                return PrivatePinStatus::Indeterminate("injected transient metadata I/O error".into());
            }
        }
        inspect_private_socket_pin(dir, dir_pin, orig_id)
    }

    #[cfg(test)]
    pub(crate) fn inject_private_pin_eio(&self, count: usize) {
        self.injected_pin_eio.store(count, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn waiting_on_dispatch_count(&self) -> usize {
        self.waiting_on_dispatch.load(std::sync::atomic::Ordering::Acquire)
    }

    async fn prepare_turn(
        &self,
        tool_name: &str,
        frame_flag: Arc<std::sync::atomic::AtomicBool>,
        turn_cancel: TurnCancel,
    ) -> (Self, Option<(u64, u64)>) {
        let mut turn = self.clone();
        turn.active_pin_id = None;
        turn.missing_cuad_error = None;
        turn.indeterminate_private_error = None;
        turn.batch_failure_meta = Arc::new(Mutex::new(None));
        turn.frame_published_in_turn = Some(frame_flag);
        turn.turn_cancel = Some(turn_cancel);
        let endpoint = self.endpoint_state.lock().unwrap().endpoint.clone();
        match endpoint {
            Endpoint::Untracked => (turn, None),
            Endpoint::Private { dir, dir_pin, .. } => {
                let orig_id = self.endpoint_state.lock().unwrap().pin.as_ref().map(|(_, id)| *id);
                match self.inspect_turn_private_pin(&dir, &dir_pin, orig_id) {
                    PrivatePinStatus::Matching(cur_id) => {
                        turn.active_pin_id = Some(cur_id);
                        (turn, Some(cur_id))
                    }
                    PrivatePinStatus::Replaced => {
                        self.invalidate_screen();
                        let mut ep = self.endpoint_state.lock().unwrap();
                        if !ep.private_notified {
                            ep.private_notified = true;
                            ep.pending_notice = Some(PendingNotice::PrivateReplaced);
                        }
                        drop(ep);
                        if let Some(lazy) = &self.lazy {
                            lazy.retire_failed("private desktop session replaced");
                        }
                        (turn, orig_id)
                    }
                    PrivatePinStatus::Missing => {
                        self.invalidate_screen();
                        if let Some(lazy) = &self.lazy {
                            lazy.retire_failed("private desktop control socket disappeared");
                        }
                        (turn, orig_id)
                    }
                    PrivatePinStatus::Indeterminate(detail) => {
                        let msg = format!("cannot verify private desktop socket pin: {detail}");
                        if tool_name == "doctor" {
                            turn.indeterminate_private_error = Some((dir, msg));
                        } else {
                            turn.missing_cuad_error = Some(msg);
                        }
                        (turn, orig_id)
                    }
                }
            }
            Endpoint::Cuad { path } => match open_cuad_socket_pin(&path) {
                Ok((new_file, new_id)) => {
                    let needs_reset = {
                        let mut ep = self.endpoint_state.lock().unwrap();
                        match &ep.pin {
                            None => {
                                ep.pin = Some((new_file.clone(), new_id));
                                ep.reset_complete_for = Some(new_id);
                                false
                            }
                            Some((_, old_id))
                                if *old_id == new_id && ep.reset_complete_for == Some(new_id) =>
                            {
                                false
                            }
                            Some(_) => {
                                ep.pending_notice = Some(PendingNotice::CuadReplaced);
                                ep.needs_frame_after_turnover = true;
                                true
                            }
                        }
                    };
                    if needs_reset {
                        self.reset_after_cuad_turnover(new_file.clone(), new_id).await;
                    }
                    if let Some(pinned) = self.backend.pinned_for_tool(&new_file) {
                        turn.backend = pinned;
                    }
                    turn.active_pin_id = Some(new_id);
                    (turn, Some(new_id))
                }
                Err(open_err) => {
                    self.invalidate_screen();
                    let prev_pin = self.endpoint_state.lock().unwrap().pin.clone();
                    if tool_name != "doctor" {
                        if let Some((old_file, old_id)) = &prev_pin {
                            if let Some(pinned) = self.backend.pinned_for_tool(old_file) {
                                turn.backend = pinned;
                            }
                            turn.active_pin_id = Some(*old_id);
                        } else {
                            turn.missing_cuad_error = Some(format!("{open_err:#}"));
                        }
                    }
                    (turn, prev_pin.map(|(_, id)| id))
                }
            },
        }
    }

    async fn finish_turn_observation(&self, entry_pin_id: Option<(u64, u64)>) -> Option<String> {
        let endpoint = self.endpoint_state.lock().unwrap().endpoint.clone();
        match endpoint {
            Endpoint::Untracked => None,
            Endpoint::Private { dir, dir_pin, .. } => {
                let orig_id = self.endpoint_state.lock().unwrap().pin.as_ref().map(|(_, id)| *id);
                let mark_replaced = || {
                    self.invalidate_screen();
                    let mut ep = self.endpoint_state.lock().unwrap();
                    if !ep.private_notified {
                        ep.private_notified = true;
                        ep.pending_notice = Some(PendingNotice::PrivateReplaced);
                    }
                    drop(ep);
                    if let Some(lazy) = &self.lazy {
                        lazy.retire_failed("private desktop session replaced");
                    }
                    "private session replaced".to_owned()
                };
                match self.inspect_turn_private_pin(&dir, &dir_pin, orig_id) {
                    PrivatePinStatus::Matching(cur_id) => {
                        if let Some(lazy) = &self.lazy {
                            let lazy_ref = lazy.clone();
                            let obs =
                                tokio::task::spawn_blocking(move || lazy_ref.observe_committed_pin(cur_id))
                                    .await
                                    .unwrap_or_else(|e| {
                                        crate::lazy_private::CommittedPinObservation::Indeterminate(format!(
                                            "join pin observation failed: {e}"
                                        ))
                                    });
                            match obs {
                                crate::lazy_private::CommittedPinObservation::Live => {}
                                crate::lazy_private::CommittedPinObservation::Replaced => {
                                    return Some(mark_replaced());
                                }
                                crate::lazy_private::CommittedPinObservation::Missing => {
                                    self.invalidate_screen();
                                    lazy.retire_failed("private desktop control socket disappeared");
                                    return Some("private desktop control socket disappeared".into());
                                }
                                crate::lazy_private::CommittedPinObservation::Exited(reason) => {
                                    self.invalidate_screen();
                                    lazy.retire_failed(reason.clone());
                                    return Some(reason);
                                }
                                crate::lazy_private::CommittedPinObservation::Indeterminate(detail) => {
                                    self.invalidate_screen();
                                    return Some(format!(
                                        "cannot verify private desktop socket pin: {detail}"
                                    ));
                                }
                            }
                        }
                        if entry_pin_id.is_some() && entry_pin_id != Some(cur_id) {
                            return Some(mark_replaced());
                        }
                        None
                    }
                    PrivatePinStatus::Replaced => Some(mark_replaced()),
                    PrivatePinStatus::Missing => {
                        self.invalidate_screen();
                        if let Some(lazy) = &self.lazy {
                            lazy.retire_failed("private desktop control socket disappeared");
                        }
                        Some("private desktop control socket disappeared".into())
                    }
                    PrivatePinStatus::Indeterminate(detail) => {
                        self.invalidate_screen();
                        Some(format!("cannot verify private desktop socket pin: {detail}"))
                    }
                }
            }
            Endpoint::Cuad { path } => {
                match open_cuad_socket_pin(&path) {
                    Ok((post_file, post_id)) => {
                        if entry_pin_id != Some(post_id) {
                            // Socket materialized or changed mid-call: never publish an unpinned/old frame!
                            self.invalidate_screen();
                            let needs_reset = {
                                let mut ep = self.endpoint_state.lock().unwrap();
                                match &ep.pin {
                                    None => {
                                        ep.pin = Some((post_file.clone(), post_id));
                                        ep.reset_complete_for = Some(post_id);
                                        false
                                    }
                                    Some((_, old_id))
                                        if *old_id == post_id && ep.reset_complete_for == Some(post_id) =>
                                    {
                                        false
                                    }
                                    Some(_) => {
                                        ep.pending_notice = Some(PendingNotice::CuadReplaced);
                                        ep.needs_frame_after_turnover = true;
                                        true
                                    }
                                }
                            };
                            if needs_reset {
                                self.reset_after_cuad_turnover(post_file, post_id).await;
                            }
                        }
                    }
                    Err(_) => {
                        self.invalidate_screen();
                    }
                }
                None
            }
        }
    }

    fn drain_notice_into(&self, res: Result<CallToolResult, ErrorData>) -> Result<CallToolResult, ErrorData> {
        let notice_kind = self.endpoint_state.lock().unwrap().pending_notice.take();
        let Some(kind) = notice_kind else {
            return res;
        };
        let screen_ready = matches!(&*self.screen.lock().unwrap(), Screen::Ready { .. });
        let text = match kind {
            PendingNotice::PrivateReplaced => PRIVATE_REPLACED_NOTICE,
            PendingNotice::CuadReplaced => match &res {
                Ok(ok_res) if ok_res.is_error != Some(true) && screen_ready => CUAD_REPLACED_NEW_SHOT_NOTICE,
                _ => CUAD_REPLACED_NEEDS_SHOT_NOTICE,
            },
        };
        match res {
            Ok(mut call_res) => {
                call_res.content.push(Content::text(text));
                Ok(call_res)
            }
            Err(mut err_data) => {
                err_data.message = format!("{}\n{text}", err_data.message).into();
                Err(err_data)
            }
        }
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
        // Resolve policy ONCE before locking `self.hand`, and never hold `self.hand`
        // across `.await` so policy revalidation cannot deadlock re-entrantly.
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
        let m = modifiers(text);
        let req = self.guard(layout_rev, Request::Click { x, y, button, count, modifiers: m });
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
        let combo = text.to_string();
        let secs = duration.clamp(0.0, 100.0);
        let req = self.guard(layout_rev, Request::KeyHold { keys: vec![combo], seconds: secs });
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

    fn inspect_endpoint_pin(ep_state: &Mutex<EndpointState>, expected_pin: Option<(u64, u64)>) -> PinCheck {
        let Some(want) = expected_pin else {
            return PinCheck::Matching;
        };
        let (recorded, endpoint) = {
            let ep = ep_state.lock().unwrap();
            (ep.pin.as_ref().map(|(_, id)| *id), ep.endpoint.clone())
        };
        if recorded.is_some() && recorded != Some(want) {
            return PinCheck::Replaced;
        }
        match endpoint {
            Endpoint::Cuad { path } => match open_cuad_socket_pin(&path) {
                Ok((_, cur)) if cur == want => PinCheck::Matching,
                Ok((_, _)) => PinCheck::Replaced,
                Err(_) => PinCheck::Missing,
            },
            Endpoint::Private { dir, dir_pin, .. } => {
                match inspect_private_socket_pin(&dir, &dir_pin, Some(want)) {
                    PrivatePinStatus::Matching(cur) if cur == want => PinCheck::Matching,
                    PrivatePinStatus::Matching(_) | PrivatePinStatus::Replaced => PinCheck::Replaced,
                    PrivatePinStatus::Missing | PrivatePinStatus::Indeterminate(_) => PinCheck::Missing,
                }
            }
            Endpoint::Untracked => PinCheck::Matching,
        }
    }

    async fn do_button(&self, button: Button, down: bool) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        self.check_cuad_available()?;
        if button != Button::Left {
            if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
                return Err(bad("take a screenshot before sending input"));
            }
            let physical = self.physical(button).await;
            self.check_not_cancelled()?;
            return self
                .blocking(move |c| c.call(&Request::PointerButton { button: physical, down }))
                .await
                .map(|_| ());
        }
        let pin_id = self.active_pin_id;
        if down {
            if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
                return Err(bad("take a screenshot before sending input"));
            }
            {
                let st = self.left_button.lock().await;
                if st.closing {
                    return Err(ErrorData::internal_error("server shutting down", None));
                }
                if st.held.is_some() {
                    return Err(bad("left mouse button is already held; call left_mouse_up first"));
                }
            }
            let p = self.physical(Button::Left).await;
            let mut st = self.left_button.clone().lock_owned().await;
            self.check_not_cancelled()?;
            if st.closing {
                return Err(ErrorData::internal_error("server shutting down", None));
            }
            if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
                return Err(bad("take a screenshot before sending input"));
            }
            match Self::inspect_endpoint_pin(&self.endpoint_state, pin_id) {
                PinCheck::Matching => {}
                PinCheck::Missing => {
                    return Err(ErrorData::internal_error(
                        "daemon socket unavailable before button press",
                        None,
                    ));
                }
                PinCheck::Replaced => {
                    st.stale_after_turnover = true;
                    return Err(ErrorData::internal_error(
                        "daemon socket replaced before button press",
                        None,
                    ));
                }
            }
            if st.held.is_some() {
                return Err(bad("left mouse button is already held; call left_mouse_up first"));
            }
            st.next_press_id += 1;
            let press_id = st.next_press_id;
            let ep_state = self.endpoint_state.clone();
            let shutdown_signaled = self.shutdown_signaled.clone();
            let backend = self.backend.clone();
            let turn_cancel = self.turn_cancel.clone();
            #[cfg(test)]
            let barrier = self.spawned_button_barrier.lock().unwrap().take();
            // Hold `OwnedMutexGuard` across `tokio::spawn` so no turnover reset or newer press
            // can overtake this task before it completes!
            st.held = Some(HeldButton { button: p, backend: backend.clone(), pin_id, press_id });
            tokio::spawn(async move {
                #[cfg(test)]
                if let Some(b_hook) = barrier {
                    b_hook.entered.notify_waiters();
                    b_hook.resume.notified().await;
                }
                if st.closing {
                    if st.held.as_ref().is_some_and(|h| h.press_id == press_id) {
                        st.held = None;
                    }
                    if Self::inspect_endpoint_pin(&ep_state, pin_id) == PinCheck::Replaced {
                        st.stale_after_turnover = true;
                    }
                    return Err(ErrorData::internal_error("server shutting down", None));
                }
                if turn_cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
                    if st.held.as_ref().is_some_and(|h| h.press_id == press_id) {
                        st.held = None;
                    }
                    return Err(ErrorData::internal_error("request cancelled", None));
                }
                let b = backend.clone();
                let worker_cancel = turn_cancel.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    if worker_cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
                        return None;
                    }
                    Some(b.call_timeout(&Request::PointerButton { button: p, down: true }, BUTTON_CALL_TIMEOUT))
                })
                .await;
                let res = match outcome {
                    Ok(None) => {
                        if st.held.as_ref().is_some_and(|h| h.press_id == press_id) {
                            st.held = None;
                        }
                        return Err(ErrorData::internal_error("request cancelled", None));
                    }
                    Ok(Some(r)) => r,
                    Err(e) => Err(anyhow::anyhow!("join button down: {e}")),
                };
                match res {
                    Ok(_) => {
                        match Self::inspect_endpoint_pin(&ep_state, pin_id) {
                            PinCheck::Replaced => {
                                log::warn!(
                                    "cuad socket replaced while {:?} mouse button press completed; release on previous daemon unconfirmed",
                                    p
                                );
                                if st.held.as_ref().is_some_and(|h| h.press_id == press_id) {
                                    st.held = None;
                                }
                                st.stale_after_turnover = true;
                            }
                            PinCheck::Matching | PinCheck::Missing => {
                                st.stale_after_turnover = false;
                            }
                        }
                        Ok(())
                    }
                    Err(e) => {
                        if shutdown_signaled.load(std::sync::atomic::Ordering::Acquire) {
                            if Self::inspect_endpoint_pin(&ep_state, pin_id) == PinCheck::Replaced
                                && st.held.as_ref().is_some_and(|h| h.press_id == press_id)
                            {
                                log::warn!(
                                    "cuad socket replaced during {:?} mouse button press failure; retiring unreleasable hold",
                                    p
                                );
                                st.held = None;
                                st.stale_after_turnover = true;
                            }
                            return Err(err(e));
                        }
                        let b2 = backend.clone();
                        let up_res = tokio::task::spawn_blocking(move || {
                            b2.call_timeout(
                                &Request::PointerButton { button: p, down: false },
                                BUTTON_CALL_TIMEOUT,
                            )
                        })
                        .await
                        .map_err(|je| anyhow::anyhow!("join compensating button up: {je}"))
                        .and_then(|r| r);
                        match up_res {
                            Ok(_) => {
                                if st.held.as_ref().is_some_and(|h| h.press_id == press_id) {
                                    st.held = None;
                                }
                                Err(err(e))
                            }
                            Err(up_err) => {
                                if Self::inspect_endpoint_pin(&ep_state, pin_id) == PinCheck::Replaced
                                    && st.held.as_ref().is_some_and(|h| h.press_id == press_id)
                                {
                                    log::warn!(
                                        "cuad socket replaced during {:?} mouse button press/compensation failure; retiring hold",
                                        p
                                    );
                                    st.held = None;
                                    st.stale_after_turnover = true;
                                }
                                Err(err(e.context(format!(
                                    "button press failed and compensating release failed: {up_err:#}"
                                ))))
                            }
                        }
                    }
                }
            })
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
        } else {
            let need_fallback = {
                let st = self.left_button.lock().await;
                if st.closing {
                    return Err(ErrorData::internal_error("server shutting down", None));
                }
                if st.held.is_none() && st.stale_after_turnover {
                    return Err(bad(
                        "no left mouse button is held on the replacement daemon session; call left_mouse_down after taking a fresh screenshot",
                    ));
                }
                st.held.is_none()
            };
            let fallback = if need_fallback {
                if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
                    return Err(bad("take a screenshot before sending input"));
                }
                Some(self.physical(Button::Left).await)
            } else {
                None
            };
            let mut st = self.left_button.clone().lock_owned().await;
            self.check_not_cancelled()?;
            if st.closing {
                return Err(ErrorData::internal_error("server shutting down", None));
            }
            if st.held.is_none() && st.stale_after_turnover {
                return Err(bad(
                    "no left mouse button is held on the replacement daemon session; call left_mouse_down after taking a fresh screenshot",
                ));
            }
            let (expected_press_id, expected_pin, p, b) = match &st.held {
                Some(held) => {
                    if Self::inspect_endpoint_pin(&self.endpoint_state, held.pin_id) == PinCheck::Replaced {
                        log::warn!(
                            "cuad socket replaced while {:?} mouse button was held; release on previous daemon unconfirmed",
                            held.button
                        );
                        st.held = None;
                        st.stale_after_turnover = true;
                        return Err(ErrorData::internal_error(
                            "daemon socket replaced before button release",
                            None,
                        ));
                    }
                    (Some(held.press_id), held.pin_id, held.button, held.backend.clone())
                }
                None => {
                    if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
                        return Err(bad("take a screenshot before sending input"));
                    }
                    match Self::inspect_endpoint_pin(&self.endpoint_state, pin_id) {
                        PinCheck::Matching => {}
                        PinCheck::Missing => {
                            return Err(ErrorData::internal_error(
                                "daemon socket unavailable before button release",
                                None,
                            ));
                        }
                        PinCheck::Replaced => {
                            st.stale_after_turnover = true;
                            return Err(ErrorData::internal_error(
                                "daemon socket replaced before button release",
                                None,
                            ));
                        }
                    }
                    (None, pin_id, fallback.unwrap_or(Button::Left), self.backend.clone())
                }
            };
            let ep_state = self.endpoint_state.clone();
            let turn_cancel = self.turn_cancel.clone();
            #[cfg(test)]
            let barrier = self.spawned_button_barrier.lock().unwrap().take();
            tokio::spawn(async move {
                #[cfg(test)]
                if let Some(b_hook) = barrier {
                    b_hook.entered.notify_waiters();
                    b_hook.resume.notified().await;
                }
                if st.closing {
                    return Err(ErrorData::internal_error("server shutting down", None));
                }
                if turn_cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
                    return Err(ErrorData::internal_error("request cancelled", None));
                }
                if let Some(want_id) = expected_press_id {
                    if !st.held.as_ref().is_some_and(|h| h.press_id == want_id && h.pin_id == expected_pin) {
                        return Err(ErrorData::internal_error(
                            "held button state changed before release",
                            None,
                        ));
                    }
                    if Self::inspect_endpoint_pin(&ep_state, expected_pin) == PinCheck::Replaced {
                        log::warn!(
                            "cuad socket replaced before {:?} mouse button release; retiring hold",
                            p
                        );
                        st.held = None;
                        st.stale_after_turnover = true;
                        return Err(ErrorData::internal_error(
                            "daemon socket replaced before button release",
                            None,
                        ));
                    }
                } else if st.held.is_some()
                    || st.stale_after_turnover
                    || Self::inspect_endpoint_pin(&ep_state, expected_pin) != PinCheck::Matching
                {
                    return Err(ErrorData::internal_error(
                        "button session state changed before release",
                        None,
                    ));
                }
                let worker_cancel = turn_cancel.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    if worker_cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
                        return None;
                    }
                    Some(b.call_timeout(&Request::PointerButton { button: p, down: false }, BUTTON_CALL_TIMEOUT))
                })
                .await;
                let res = match outcome {
                    Ok(None) => return Err(ErrorData::internal_error("request cancelled", None)),
                    Ok(Some(r)) => r,
                    Err(e) => Err(anyhow::anyhow!("join button up: {e}")),
                };
                match res {
                    Ok(_) => {
                        if let Some(want_id) = expected_press_id {
                            if st.held.as_ref().is_some_and(|h| h.press_id == want_id) {
                                st.held = None;
                            }
                        }
                        Ok(())
                    }
                    Err(e) => {
                        if let Some(want_id) = expected_press_id {
                            if Self::inspect_endpoint_pin(&ep_state, expected_pin) == PinCheck::Replaced
                                && st.held.as_ref().is_some_and(|h| h.press_id == want_id)
                            {
                                log::warn!(
                                    "cuad socket replaced during {:?} mouse button release failure; retiring hold",
                                    p
                                );
                                st.held = None;
                                st.stale_after_turnover = true;
                            }
                        }
                        Err(err(e))
                    }
                }
            })
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
        }
    }

    #[cfg(test)]
    pub(crate) fn install_spawned_button_barrier(&self) -> SpawnedButtonBarrier {
        let barrier = SpawnedButtonBarrier {
            entered: Arc::new(tokio::sync::Notify::new()),
            resume: Arc::new(tokio::sync::Notify::new()),
        };
        *self.spawned_button_barrier.lock().unwrap() = Some(barrier.clone());
        barrier
    }

    #[cfg(test)]
    pub(crate) async fn shutdown_cleanup(&self) -> anyhow::Result<()> {
        self.shutdown_signaled.store(true, std::sync::atomic::Ordering::Release);
        cleanup_left_button(&self.left_button).await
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
                    let target = self.screen.lock().unwrap().target();
                    *self.screen.lock().unwrap() = Screen::AwaitingFrame(target);
                }
                return Err(e);
            }
        };
        if view.layout_rev != 0 && zoomed.layout_rev != view.layout_rev {
            let target = self.screen.lock().unwrap().target();
            *self.screen.lock().unwrap() = Screen::AwaitingFrame(target);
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
            transport_guard: None,
            waiting_on_dispatch: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            injected_pin_eio: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            spawned_button_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            pre_observation_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            last_raw_before_observation: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            post_observation_barrier: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            partial_line_notify: Arc::new(Mutex::new(None)),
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
        let s = self.do_cursor_position().await?;
        Ok(CallToolResult::success(vec![Content::text(s)]))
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
                let report = serde_json::json!({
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

impl CuaServer {
    async fn ensure_lazy_signals_armed(&self) -> Result<(), ErrorData> {
        let Some(sig_mutex) = &self.lazy_signals else {
            return Ok(());
        };
        // Clean up any stale `Arming` thread left behind if an earlier arming future was dropped,
        // always joining outside `sig_mutex`!
        loop {
            let stale_handle = {
                let mut guard = sig_mutex.lock().await;
                match &mut *guard {
                    LazySignalState::Armed { .. } => return Ok(()),
                    LazySignalState::Arming { stop_tx, handle } => {
                        let _ = stop_tx.send(true);
                        let h = handle.take();
                        *guard = LazySignalState::Unarmed;
                        h
                    }
                    LazySignalState::Unarmed => break,
                }
            };
            if let Some(h) = stale_handle {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = h.join();
                })
                .await;
            }
        }

        let mut guard = sig_mutex.lock().await;
        if matches!(&*guard, LazySignalState::Armed { .. }) {
            return Ok(());
        }
        let Some(lazy) = self.lazy.clone() else {
            return Ok(());
        };
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<anyhow::Result<()>>();
        let shutdown_tx = self.shutdown_tx.clone();
        let shutdown_signaled = self.shutdown_signaled.clone();
        let handle = std::thread::Builder::new()
            .name("kmscua-lazy-sig".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_io().build() {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = ack_tx.send(Err(anyhow::anyhow!("create lazy signal runtime: {e}")));
                        return;
                    }
                };
                rt.block_on(async move {
                    use tokio::signal::unix::{signal, SignalKind};
                    let signals = (|| -> anyhow::Result<_> {
                        Ok((
                            signal(SignalKind::terminate())?,
                            signal(SignalKind::hangup())?,
                            signal(SignalKind::interrupt())?,
                        ))
                    })();
                    let (mut term, mut hup, mut int) = match signals {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = ack_tx.send(Err(e.context("register lazy signal handlers")));
                            return;
                        }
                    };
                    if ack_tx.send(Ok(())).is_err() {
                        return;
                    }
                    let fired = tokio::select! {
                        _ = term.recv() => true,
                        _ = hup.recv() => true,
                        _ = int.recv() => true,
                        _ = async {
                            while !*stop_rx.borrow_and_update() {
                                if stop_rx.changed().await.is_err() {
                                    break;
                                }
                            }
                        } => false,
                    };
                    if fired {
                        shutdown_signaled.store(true, std::sync::atomic::Ordering::Release);
                        let _ = shutdown_tx.send(true);
                        lazy.begin_shutdown();
                    }
                });
            })
            .map_err(|e| ErrorData::internal_error(format!("spawn lazy signal thread: {e}"), None))?;

        // Store the join handle in `Arming` BEFORE awaiting `ack_rx` so dropping this future can
        // never detach `kmscua-lazy-sig`!
        *guard = LazySignalState::Arming { stop_tx: stop_tx.clone(), handle: Some(handle) };
        match ack_rx.await {
            Ok(Ok(())) => {
                if let LazySignalState::Arming { stop_tx: stx, handle: h } =
                    std::mem::replace(&mut *guard, LazySignalState::Unarmed)
                {
                    *guard = LazySignalState::Armed { stop_tx: stx, handle: h };
                }
                Ok(())
            }
            Ok(Err(e)) => {
                let to_join = match std::mem::replace(&mut *guard, LazySignalState::Unarmed) {
                    LazySignalState::Arming { stop_tx: stx, handle: h }
                    | LazySignalState::Armed { stop_tx: stx, handle: h } => {
                        let _ = stx.send(true);
                        h
                    }
                    LazySignalState::Unarmed => None,
                };
                drop(guard);
                if let Some(h) = to_join {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = h.join();
                    })
                    .await;
                }
                Err(err(e))
            }
            Err(_) => {
                let to_join = match std::mem::replace(&mut *guard, LazySignalState::Unarmed) {
                    LazySignalState::Arming { stop_tx: stx, handle: h }
                    | LazySignalState::Armed { stop_tx: stx, handle: h } => {
                        let _ = stx.send(true);
                        h
                    }
                    LazySignalState::Unarmed => None,
                };
                drop(guard);
                if let Some(h) = to_join {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = h.join();
                    })
                    .await;
                }
                Err(ErrorData::internal_error("lazy signal thread exited before arming", None))
            }
        }
    }

    async fn stop_lazy_signals(&self) {
        let Some(sig_mutex) = &self.lazy_signals else {
            return;
        };
        let handle = {
            let mut guard = sig_mutex.lock().await;
            match std::mem::replace(&mut *guard, LazySignalState::Unarmed) {
                LazySignalState::Unarmed => None,
                LazySignalState::Arming { stop_tx, handle } | LazySignalState::Armed { stop_tx, handle } => {
                    let _ = stop_tx.send(true);
                    handle
                }
            }
        };
        if let Some(h) = handle {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = h.join();
            })
            .await;
        }
    }

    fn commit_lazy_endpoint(
        &self,
        desktop: &kmscua_desktop::private_desktop::PrivateDesktop,
    ) -> anyhow::Result<(u64, u64)> {
        let pin_id = desktop.socket_pin_id();
        let next_ep = EndpointState::from_pinned_private(desktop.endpoint(), pin_id)?;
        let mut ep = self.endpoint_state.lock().unwrap();
        if matches!(ep.endpoint, Endpoint::Untracked) {
            *ep = next_ep;
        }
        drop(ep);
        *self.screen.lock().unwrap() = Screen::AwaitingFrame(DisplayTarget::All);
        Ok(pin_id)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CuaServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        struct InFlightGuard(Option<Arc<LazyTransportGuard>>);
        impl Drop for InFlightGuard {
            fn drop(&mut self) {
                if let Some(g) = &self.0 {
                    g.in_flight_handlers.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                }
            }
        }
        if let Some(g) = &self.transport_guard {
            g.in_flight_handlers.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        let _in_flight = InFlightGuard(self.transport_guard.clone());

        struct DispatchWaitGuard<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for DispatchWaitGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
        let ct = context.ct.clone();
        let _turn = {
            self.waiting_on_dispatch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let _wait_guard = DispatchWaitGuard(&self.waiting_on_dispatch);
            tokio::select! {
                biased;
                _ = ct.cancelled() => {
                    return Err(ErrorData::internal_error("request cancelled", None));
                }
                guard = self.dispatch.lock() => guard,
            }
        };
        if ct.is_cancelled() {
            return Err(ErrorData::internal_error("request cancelled", None));
        }
        if self.shutdown_signaled.load(std::sync::atomic::Ordering::Acquire) || *self.shutdown_rx.borrow() {
            return Err(ErrorData::internal_error("server shutting down", None));
        }

        // Only recognized tools may materialize a lazy private desktop; unknown tool names
        // fall straight through to the router without arming signals or spawning Python.
        let tool_name_str = request.name.as_ref().to_owned();
        if let Some(lazy) = &self.lazy {
            if self.tool_router.map.contains_key(tool_name_str.as_str()) {
                if let Err(sig_err) = self.ensure_lazy_signals_armed().await {
                    if ct.is_cancelled() {
                        return Err(ErrorData::internal_error("request cancelled", None));
                    }
                    return self.drain_notice_into(Err(sig_err));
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
                let adm = lazy
                    .ensure_started(
                        tool_name_str.as_str(),
                        move || ct_check.is_cancelled(),
                        async move { ct_wait.cancelled().await },
                        &self.shutdown_rx,
                        |desktop| self.commit_lazy_endpoint(desktop),
                    )
                    .await;
                if let Err(adm_err) = adm {
                    if ct.is_cancelled() {
                        return Err(ErrorData::internal_error("request cancelled", None));
                    }
                    return self.drain_notice_into(Err(adm_err));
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
        #[cfg(test)]
        {
            let raw_summary = match &raw_result {
                Ok(res) => res
                    .content
                    .iter()
                    .filter_map(|c| c.as_text().map(|t| t.text.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => e.message.to_string(),
            };
            *self.last_raw_before_observation.lock().unwrap() = Some(raw_summary);
            let pre_barrier = self.pre_observation_barrier.lock().unwrap().clone();
            if let Some(b) = pre_barrier {
                b.entered.notify_one();
                b.resume.notified().await;
            }
        }
        let mut pin_loss = self.finish_turn_observation(entry_pin_id).await;
        #[cfg(test)]
        {
            let barrier = self.post_observation_barrier.lock().unwrap().clone();
            if let Some(b) = barrier {
                b.entered.notify_one();
                b.resume.notified().await;
            }
        }
        if ct.is_cancelled() {
            return Err(ErrorData::internal_error("request cancelled", None));
        }
        // Fast zero-syscall post-await recheck of committed generation + live bit before publication!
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
            // Suppress stale images, focus, hints, launch prefixes, AND any raw helper refusal
            // text from a retired/unverified session when the committed session pin was lost,
            // replaced, or unverified before publication!
            if tool_name_str == "doctor" {
                let buttons = self.hand.lock().await.as_ref().map(|(_, h)| h.clone());
                let diag = match &self.lazy {
                    Some(lazy) => lazy.current_failed_doctor(buttons),
                    None => self.backend.doctor(buttons),
                };
                raw_result = Ok(CallToolResult::success(vec![Content::text(diag)]));
            } else {
                let recorded_batch_idx = *turn_server.batch_failure_meta.lock().unwrap();
                match raw_result {
                    Ok(mut ok_res) if ok_res.is_error == Some(true) => {
                        let idx = recorded_batch_idx.unwrap_or(0);
                        ok_res.content = vec![Content::text(format!(
                            "actions[{idx}] failed: {loss_msg}. Stopped after {idx} completed actions."
                        ))];
                        raw_result = Ok(ok_res);
                    }
                    Ok(_) | Err(_) => {
                        raw_result = Err(ErrorData::internal_error(loss_msg, None));
                    }
                }
            }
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

async fn cleanup_left_button(left_button: &Arc<tokio::sync::Mutex<LeftButtonState>>) -> anyhow::Result<()> {
    let mut st =
        tokio::time::timeout(BUTTON_CALL_TIMEOUT + Duration::from_millis(500), left_button.lock())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "timed out waiting for in-flight left mouse button press during shutdown; release unconfirmed"
                )
            })?;
    st.closing = true;
    let Some(held) = st.held.clone() else {
        return Ok(());
    };
    let button = held.button;
    let b = held.backend;
    let res = tokio::time::timeout(
        CLEANUP_BUTTON_TIMEOUT + Duration::from_millis(250),
        tokio::task::spawn_blocking(move || {
            b.call_timeout(&Request::PointerButton { button, down: false }, CLEANUP_BUTTON_TIMEOUT)
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out releasing held {button:?} button during shutdown"))?
    .map_err(|e| anyhow::anyhow!("join left button cleanup: {e}"))?;
    match res {
        Ok(_) => {
            st.held = None;
            Ok(())
        }
        Err(e) => Err(e.context(format!("failed to release held {button:?} button during shutdown"))),
    }
}

pub async fn serve_stdio(
    backend: Arc<dyn Backend>,
    policy: SessionPolicy,
    max_side: Option<u32>,
) -> anyhow::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut int = signal(SignalKind::interrupt())?;
    let server = CuaServer::new_with_policy(backend.clone(), policy, max_side.unwrap_or(MAX_IMAGE_SIDE));
    let left_button = server.left_button.clone();
    let shutdown_signaled = server.shutdown_signaled.clone();
    let result = tokio::select! {
        r = serve(server) => r,
        _ = term.recv() => Ok(()),
        _ = hup.recv() => Ok(()),
        _ = int.recv() => Ok(()),
    };
    shutdown_signaled.store(true, std::sync::atomic::Ordering::Release);
    backend.interrupt_active();
    let cleanup = cleanup_left_button(&left_button).await;
    backend.shutdown();
    match (result, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(c)) => Err(c),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(c)) => {
            log::error!("shutdown left-button cleanup failed: {c:#}");
            Err(e)
        }
    }
}

pub async fn serve_stdio_lazy(
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    policy: SessionPolicy,
    max_side: Option<u32>,
) -> anyhow::Result<()> {
    serve_stdio_lazy_with_io_and_budgets(
        tokio::io::stdin(),
        tokio::io::stdout(),
        lazy,
        policy,
        max_side,
        true,
        POST_EOF_RESPONSE_DRAIN_BUDGET,
        ACTIVE_STDOUT_WRITE_STALL_BUDGET,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn serve_stdio_lazy_with_io<R, W>(
    raw_in: R,
    raw_out: W,
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    policy: SessionPolicy,
    max_side: Option<u32>,
    arm_os_signals: bool,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    serve_stdio_lazy_with_io_and_budgets(
        raw_in,
        raw_out,
        lazy,
        policy,
        max_side,
        arm_os_signals,
        POST_EOF_RESPONSE_DRAIN_BUDGET,
        ACTIVE_STDOUT_WRITE_STALL_BUDGET,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn serve_stdio_lazy_with_io_and_budget<R, W>(
    raw_in: R,
    raw_out: W,
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    policy: SessionPolicy,
    max_side: Option<u32>,
    arm_os_signals: bool,
    drain_budget: Duration,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    serve_stdio_lazy_with_io_and_budgets(
        raw_in,
        raw_out,
        lazy,
        policy,
        max_side,
        arm_os_signals,
        drain_budget,
        drain_budget,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn serve_stdio_lazy_with_server<R, W>(
    mut server: CuaServer,
    raw_in: R,
    raw_out: W,
    drain_budget: Duration,
    write_stall_budget: Duration,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let lazy = server.lazy.clone().expect("serve_stdio_lazy_with_server requires lazy server");
    run_lazy_server_stdio(&mut server, raw_in, raw_out, lazy, drain_budget, write_stall_budget).await
}

pub(crate) async fn serve_stdio_lazy_with_io_and_budgets<R, W>(
    raw_in: R,
    raw_out: W,
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    policy: SessionPolicy,
    max_side: Option<u32>,
    arm_os_signals: bool,
    drain_budget: Duration,
    write_stall_budget: Duration,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut server =
        CuaServer::new_lazy(lazy.clone(), policy, max_side.unwrap_or(MAX_IMAGE_SIDE), arm_os_signals);
    run_lazy_server_stdio(&mut server, raw_in, raw_out, lazy, drain_budget, write_stall_budget).await
}

async fn run_lazy_server_stdio<R, W>(
    server: &mut CuaServer,
    raw_in: R,
    raw_out: W,
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    drain_budget: Duration,
    write_stall_budget: Duration,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let backend: Arc<dyn Backend> = lazy.clone();
    let left_button = server.left_button.clone();
    let shutdown_signaled = server.shutdown_signaled.clone();
    let shutdown_tx = server.shutdown_tx.clone();
    let mut shutdown_rx = server.shutdown_rx.clone();

    #[allow(unused_mut)]
    let mut guard_init = LazyTransportGuard::new(
        shutdown_signaled.clone(),
        shutdown_tx.clone(),
        lazy.clone(),
        backend.clone(),
    );
    #[cfg(test)]
    {
        guard_init.partial_line_notify = server.partial_line_notify.lock().unwrap().clone();
    }
    let transport_guard = Arc::new(guard_init);
    server.transport_guard = Some(transport_guard.clone());

    let result = {
        let serve_fut = serve_lazy_io(
            server.clone(),
            raw_in,
            raw_out,
            transport_guard.clone(),
            drain_budget,
            write_stall_budget,
        );
        tokio::pin!(serve_fut);
        tokio::select! {
            biased;
            r = &mut serve_fut => r,
            _ = async {
                while !*shutdown_rx.borrow_and_update() {
                    if shutdown_rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => {
                // R4 SF3: On forced signal/transport shutdown while a serving reply may hold the
                // writer mutex, abort and wake any blocked write FIRST, then give `serve_fut` a
                // short bounded window to unwind before dropping its stack-owned task guard!
                transport_guard.abort_and_wake_writes_for_shutdown();
                match tokio::time::timeout(Duration::from_millis(120), &mut serve_fut).await {
                    Ok(r) => r,
                    Err(_) => Ok(()),
                }
            }
        }
    };

    shutdown_signaled.store(true, std::sync::atomic::Ordering::Release);
    let _ = shutdown_tx.send(true);
    transport_guard.abort_and_wake_writes_for_shutdown();
    backend.interrupt_active();
    let button_cleanup = cleanup_left_button(&left_button).await;
    backend.shutdown();
    let lazy_cleanup = lazy.finish_shutdown().await;
    server.stop_lazy_signals().await;

    // Locked rmcp 1.8.0 maps input read errors to `None` (normal close) and logs output write
    // errors / response-drain timeouts without returning them; always preserve the FIRST recorded
    // transport I/O or incomplete drain error through driver termination!
    let first_transport_err = transport_guard.take_first_error();
    let effective_result = match (first_transport_err, result) {
        (Some(io_msg), _) => Err(anyhow::anyhow!("{io_msg}")),
        (None, Err(e)) => Err(e),
        (None, Ok(())) => Ok(()),
    };

    match (effective_result, button_cleanup, lazy_cleanup) {
        (Err(e), _, lazy_res) => {
            if let Err(le) = lazy_res {
                log::error!("lazy shutdown error: {le:#}");
            }
            Err(e)
        }
        (Ok(()), Err(be), Err(le)) => {
            log::error!("shutdown left-button cleanup failed: {be:#}");
            Err(le)
        }
        (Ok(()), Err(be), Ok(())) => Err(be),
        (Ok(()), Ok(()), Err(le)) => Err(le),
        (Ok(()), Ok(()), Ok(())) => Ok(()),
    }
}

/// Outer driver stack-owned cancellation guard for `pump_handle` and `watchdog_handle`.
/// Never cloned into the spawned tasks themselves so aborting/dropping the outer driver during
/// idle preflight with `stdin` held open immediately aborts both tasks and releases `raw_in`.
struct TransportTasksGuard {
    pump_stop_tx: tokio::sync::watch::Sender<bool>,
    watchdog_stop_tx: tokio::sync::watch::Sender<bool>,
    pump_handle: Option<tokio::task::JoinHandle<()>>,
    watchdog_handle: Option<tokio::task::JoinHandle<()>>,
}

impl TransportTasksGuard {
    fn signal_and_abort(&mut self) {
        let _ = self.pump_stop_tx.send(true);
        let _ = self.watchdog_stop_tx.send(true);
        if let Some(ref h) = self.watchdog_handle {
            h.abort();
        }
        if let Some(ref h) = self.pump_handle {
            h.abort();
        }
    }

    async fn stop_and_join(&mut self) {
        let _ = self.pump_stop_tx.send(true);
        let _ = self.watchdog_stop_tx.send(true);
        if let Some(wh) = self.watchdog_handle.take() {
            let mut wh = wh;
            if tokio::time::timeout(Duration::from_millis(80), &mut wh).await.is_err() {
                wh.abort();
                let _ = wh.await;
            }
        }
        if let Some(ph) = self.pump_handle.take() {
            let mut ph = ph;
            if tokio::time::timeout(Duration::from_millis(80), &mut ph).await.is_err() {
                ph.abort();
                let _ = ph.await;
            }
        }
    }
}

impl Drop for TransportTasksGuard {
    fn drop(&mut self) {
        self.signal_and_abort();
    }
}

struct LazyTransportGuard {
    created_at: Instant,
    shutdown_signaled: Arc<std::sync::atomic::AtomicBool>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    eof_tx: tokio::sync::watch::Sender<bool>,
    eof_rx: tokio::sync::watch::Receiver<bool>,
    pump_stop_tx: tokio::sync::watch::Sender<bool>,
    pump_stop_rx: tokio::sync::watch::Receiver<bool>,
    watchdog_stop_tx: tokio::sync::watch::Sender<bool>,
    watchdog_stop_rx: tokio::sync::watch::Receiver<bool>,
    write_stall_notify: tokio::sync::Notify,
    abort_notify: tokio::sync::Notify,
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    backend: Arc<dyn Backend>,
    first_error: Mutex<Option<String>>,
    in_flight_handlers: std::sync::atomic::AtomicUsize,
    pending_request_ids: Mutex<std::collections::HashSet<String>>,
    writer_pending: std::sync::atomic::AtomicBool,
    write_blocked_since_ns: std::sync::atomic::AtomicU64,
    abort_writes: std::sync::atomic::AtomicBool,
    shutdown_aborted_writes: std::sync::atomic::AtomicBool,
    blocked_writer_waker: Mutex<Option<std::task::Waker>>,
    #[cfg(test)]
    partial_line_notify: Option<Arc<tokio::sync::Notify>>,
}

impl LazyTransportGuard {
    fn new(
        shutdown_signaled: Arc<std::sync::atomic::AtomicBool>,
        shutdown_tx: tokio::sync::watch::Sender<bool>,
        lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
        backend: Arc<dyn Backend>,
    ) -> Self {
        let (eof_tx, eof_rx) = tokio::sync::watch::channel(false);
        let (pump_stop_tx, pump_stop_rx) = tokio::sync::watch::channel(false);
        let (watchdog_stop_tx, watchdog_stop_rx) = tokio::sync::watch::channel(false);
        Self {
            created_at: Instant::now(),
            shutdown_signaled,
            shutdown_tx,
            eof_tx,
            eof_rx,
            pump_stop_tx,
            pump_stop_rx,
            watchdog_stop_tx,
            watchdog_stop_rx,
            write_stall_notify: tokio::sync::Notify::new(),
            abort_notify: tokio::sync::Notify::new(),
            lazy,
            backend,
            first_error: Mutex::new(None),
            in_flight_handlers: std::sync::atomic::AtomicUsize::new(0),
            pending_request_ids: Mutex::new(std::collections::HashSet::new()),
            writer_pending: std::sync::atomic::AtomicBool::new(false),
            write_blocked_since_ns: std::sync::atomic::AtomicU64::new(0),
            abort_writes: std::sync::atomic::AtomicBool::new(false),
            shutdown_aborted_writes: std::sync::atomic::AtomicBool::new(false),
            blocked_writer_waker: Mutex::new(None),
            #[cfg(test)]
            partial_line_notify: None,
        }
    }

    fn now_offset_ns(&self) -> u64 {
        let ns = self.created_at.elapsed().as_nanos();
        (ns.min(u128::from(u64::MAX - 1)) as u64).max(1)
    }

    fn note_write_blocked(&self) {
        let now_ns = self.now_offset_ns();
        if self
            .write_blocked_since_ns
            .compare_exchange(
                0,
                now_ns,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            self.write_stall_notify.notify_waiters();
        }
    }

    fn note_write_progress(&self, still_pending: bool) {
        if still_pending {
            self.write_blocked_since_ns.store(self.now_offset_ns(), std::sync::atomic::Ordering::Release);
            self.write_stall_notify.notify_waiters();
        } else {
            self.write_blocked_since_ns.store(0, std::sync::atomic::Ordering::Release);
        }
    }

    fn current_write_stall_deadline(&self, budget: Duration) -> Option<tokio::time::Instant> {
        let since_ns = self.write_blocked_since_ns.load(std::sync::atomic::Ordering::Acquire);
        if since_ns == 0 {
            return None;
        }
        let blocked_at = self.created_at + Duration::from_nanos(since_ns);
        Some(tokio::time::Instant::from_std(blocked_at + budget))
    }

    fn is_write_still_stalled(&self, budget: Duration) -> bool {
        let since_ns = self.write_blocked_since_ns.load(std::sync::atomic::Ordering::Acquire);
        if since_ns == 0 {
            return false;
        }
        let blocked_at = self.created_at + Duration::from_nanos(since_ns);
        Instant::now() >= blocked_at + budget
    }

    fn record_incoming_request_line(&self, line: &[u8]) {
        // Strip only RFC 8259 JSON whitespace (`' '`, `'\t'`, `'\r'`, `'\n'`) so control bytes
        // like form-feed (`\x0c`) that `serde_json` / `rmcp` reject as ID-less `-32700` parse
        // errors are rejected identically here and never leave a phantom pending request ID.
        let trimmed = match std::str::from_utf8(line) {
            Ok(s) => s.trim_matches([' ', '\t', '\r', '\n']),
            Err(_) => return,
        };
        if trimmed.is_empty() {
            return;
        }
        // Track requests that deserialize as `rmcp::model::ClientJsonRpcMessage::Request`
        // (including custom request methods, for which `rmcp`'s default `-32601` handler echoes
        // `req.id`); malformed JSON or invalid request envelopes that fail `ClientJsonRpcMessage`
        // deserialization emit a `-32700` parse error omitting `"id"`.
        if let Ok(rmcp::model::JsonRpcMessage::Request(req)) =
            serde_json::from_str::<rmcp::model::ClientJsonRpcMessage>(trimmed)
        {
            if let Ok(id_key) = serde_json::to_string(&req.id) {
                self.pending_request_ids.lock().unwrap().insert(id_key);
            }
        }
    }

    fn record_flushed_response_ids(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let mut set = self.pending_request_ids.lock().unwrap();
        for id in ids {
            set.remove(id);
        }
    }

    fn has_incomplete_drain(&self) -> bool {
        self.writer_pending.load(std::sync::atomic::Ordering::Acquire)
            || self.in_flight_handlers.load(std::sync::atomic::Ordering::Acquire) > 0
            || !self.pending_request_ids.lock().unwrap().is_empty()
    }

    fn record_first_error(&self, msg: String) {
        let mut slot = self.first_error.lock().unwrap();
        if slot.is_none() {
            *slot = Some(msg);
        }
    }

    fn close_admission_and_notify_sync(&self) {
        self.shutdown_signaled.store(true, std::sync::atomic::Ordering::Release);
        self.lazy.begin_shutdown();
        self.backend.interrupt_active();
    }

    fn wake_blocked_writer(&self) {
        if let Some(w) = self.blocked_writer_waker.lock().unwrap().take() {
            w.wake();
        }
    }

    fn abort_and_wake_writes_for_shutdown(&self) {
        self.shutdown_aborted_writes.store(true, std::sync::atomic::Ordering::Release);
        self.abort_writes.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.pump_stop_tx.send(true);
        self.abort_notify.notify_waiters();
        self.wake_blocked_writer();
    }

    fn on_stdin_eof(&self) {
        self.close_admission_and_notify_sync();
        let _ = self.eof_tx.send(true);
    }

    fn on_stdin_error(&self, err_msg: String) {
        // Record the stdin read error FIRST, then immediately abort/wake any blocked preflight or
        // inline `rmcp` parse-error write and signal outer driver shutdown WITHOUT stopping the
        // watchdog prematurely!
        self.record_first_error(format!("MCP stdin read failed: {err_msg}"));
        self.abort_writes.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.pump_stop_tx.send(true);
        self.close_admission_and_notify_sync();
        self.abort_notify.notify_waiters();
        self.wake_blocked_writer();
        let _ = self.eof_tx.send(true);
        let _ = self.shutdown_tx.send(true);
    }

    fn on_stdout_error(&self, err: &std::io::Error) {
        self.record_first_error(format!("MCP stdout write failed: {err}"));
        let _ = self.pump_stop_tx.send(true);
        self.close_admission_and_notify_sync();
        self.abort_notify.notify_waiters();
        let _ = self.shutdown_tx.send(true);
    }

    fn abort_stalled_transport(&self, reason: &str) {
        self.record_first_error(reason.to_owned());
        self.abort_writes.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.pump_stop_tx.send(true);
        self.close_admission_and_notify_sync();
        self.abort_notify.notify_waiters();
        self.wake_blocked_writer();
        let _ = self.shutdown_tx.send(true);
    }

    fn on_eof_drain_deadline_expired(&self) -> bool {
        let incomplete = self.has_incomplete_drain();
        if incomplete {
            self.record_first_error(
                "MCP stdout response drain timed out after stdin EOF (incomplete output)".to_owned(),
            );
        }
        self.abort_writes.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.pump_stop_tx.send(true);
        self.abort_notify.notify_waiters();
        self.wake_blocked_writer();
        if incomplete {
            self.close_admission_and_notify_sync();
            let _ = self.shutdown_tx.send(true);
        }
        incomplete
    }

    fn take_first_error(&self) -> Option<String> {
        self.first_error.lock().unwrap().take()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinEnd {
    Eof,
    Error,
}

struct EofWatchReader<R, F> {
    inner: R,
    eof_fired: bool,
    on_eof: Option<F>,
}

impl<R, F> EofWatchReader<R, F> {
    fn new(inner: R, on_eof: F) -> Self {
        Self { inner, eof_fired: false, on_eof: Some(on_eof) }
    }
}

impl<R, F> tokio::io::AsyncRead for EofWatchReader<R, F>
where
    R: tokio::io::AsyncRead + Unpin,
    F: FnOnce(StdinEnd, Option<String>) + Unpin,
{
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let this = self.as_mut().get_mut();
        let poll = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
        match &poll {
            std::task::Poll::Ready(Ok(())) if buf.filled().len() == before => {
                if !this.eof_fired {
                    this.eof_fired = true;
                    if let Some(cb) = this.on_eof.take() {
                        cb(StdinEnd::Eof, None);
                    }
                }
            }
            std::task::Poll::Ready(Err(e)) => {
                if !this.eof_fired {
                    this.eof_fired = true;
                    if let Some(cb) = this.on_eof.take() {
                        cb(StdinEnd::Error, Some(e.to_string()));
                    }
                }
            }
            _ => {}
        }
        poll
    }
}

struct ChannelInputReader {
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    cur: Vec<u8>,
    off: usize,
}

impl ChannelInputReader {
    fn new(rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self { rx, cur: Vec::new(), off: 0 }
    }
}

impl tokio::io::AsyncRead for ChannelInputReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }
        let this = self.as_mut().get_mut();
        if this.off < this.cur.len() {
            let take = (this.cur.len() - this.off).min(buf.remaining());
            buf.put_slice(&this.cur[this.off..this.off + take]);
            this.off += take;
            if this.off >= this.cur.len() {
                this.cur.clear();
                this.off = 0;
            }
            return std::task::Poll::Ready(Ok(()));
        }
        match this.rx.poll_recv(cx) {
            std::task::Poll::Ready(Some(chunk)) => {
                let take = chunk.len().min(buf.remaining());
                buf.put_slice(&chunk[..take]);
                if take < chunk.len() {
                    this.cur = chunk;
                    this.off = take;
                }
                std::task::Poll::Ready(Ok(()))
            }
            std::task::Poll::Ready(None) => std::task::Poll::Ready(Ok(())),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

const MAX_JSONRPC_INPUT_LINE_BYTES: usize = 8 << 20;

/// Persistent line-atomic JSON-RPC reader: buffers partial non-`\n`-terminated bytes internally
/// and exposes bytes to `rmcp` ONLY once a complete `\n`-terminated line (or EOF) has arrived,
/// preventing `rmcp 1.8.0` from discarding an in-flight request prefix when a concurrent handler
/// completion cancels `transport.receive()`.
struct AtomicLineJsonRpcReader<R> {
    inner: R,
    guard: Option<Arc<LazyTransportGuard>>,
    ready: std::collections::VecDeque<u8>,
    pending_line: Vec<u8>,
    discarding_oversized: bool,
    eof_seen: bool,
}

impl<R> AtomicLineJsonRpcReader<R> {
    fn new(inner: R, guard: Option<Arc<LazyTransportGuard>>) -> Self {
        Self {
            inner,
            guard,
            ready: std::collections::VecDeque::new(),
            pending_line: Vec::new(),
            discarding_oversized: false,
            eof_seen: false,
        }
    }

    fn drain_ready(&mut self, buf: &mut tokio::io::ReadBuf<'_>) -> usize {
        let take = self.ready.len().min(buf.remaining());
        if take == 0 {
            return 0;
        }
        let (front, back) = self.ready.as_slices();
        if take <= front.len() {
            buf.put_slice(&front[..take]);
        } else {
            buf.put_slice(front);
            buf.put_slice(&back[..take - front.len()]);
        }
        self.ready.drain(..take);
        take
    }
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for AtomicLineJsonRpcReader<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }
        let this = self.as_mut().get_mut();
        if this.drain_ready(buf) > 0 {
            return std::task::Poll::Ready(Ok(()));
        }
        if this.eof_seen {
            return std::task::Poll::Ready(Ok(()));
        }

        let mut scratch = [0u8; 8192];
        loop {
            let mut rbuf = tokio::io::ReadBuf::new(&mut scratch);
            match std::pin::Pin::new(&mut this.inner).poll_read(cx, &mut rbuf) {
                std::task::Poll::Pending => {
                    #[cfg(test)]
                    if !this.pending_line.is_empty() {
                        if let Some(n) = this.guard.as_ref().and_then(|g| g.partial_line_notify.as_ref()) {
                            n.notify_one();
                        }
                    }
                    return std::task::Poll::Pending;
                }
                std::task::Poll::Ready(Err(e)) => return std::task::Poll::Ready(Err(e)),
                std::task::Poll::Ready(Ok(())) => {
                    let chunk = rbuf.filled();
                    if chunk.is_empty() {
                        this.eof_seen = true;
                        if this.discarding_oversized {
                            this.discarding_oversized = false;
                            this.pending_line.clear();
                            this.ready.extend(b"\x00oversized_jsonrpc_line");
                        } else if !this.pending_line.is_empty() {
                            if let Some(g) = &this.guard {
                                g.record_incoming_request_line(&this.pending_line);
                            }
                            this.ready.extend(this.pending_line.drain(..));
                        }
                        let _ = this.drain_ready(buf);
                        return std::task::Poll::Ready(Ok(()));
                    }
                    for &b in chunk {
                        if b == b'\n' {
                            if this.discarding_oversized {
                                this.discarding_oversized = false;
                                this.pending_line.clear();
                                this.ready.extend(b"\x00oversized_jsonrpc_line\n");
                            } else {
                                if let Some(g) = &this.guard {
                                    g.record_incoming_request_line(&this.pending_line);
                                }
                                this.ready.extend(this.pending_line.drain(..));
                                this.ready.push_back(b'\n');
                            }
                        } else if !this.discarding_oversized {
                            if this.pending_line.len() < MAX_JSONRPC_INPUT_LINE_BYTES {
                                this.pending_line.push(b);
                            } else {
                                this.pending_line.clear();
                                this.discarding_oversized = true;
                            }
                        }
                    }
                    if this.drain_ready(buf) > 0 {
                        return std::task::Poll::Ready(Ok(()));
                    }
                }
            }
        }
    }
}

const MAX_TRACKED_JSONRPC_ID_BYTES: usize = MAX_JSONRPC_INPUT_LINE_BYTES;

#[derive(Default)]
struct ResponseIdScanner {
    depth: u32,
    in_str: bool,
    escaped: bool,
    expect_key_at_depth1: bool,
    reading_key: Option<Vec<u8>>,
    after_id_key: bool,
    capturing_id_str: bool,
    capturing_id_prim: bool,
    id_raw: Vec<u8>,
    id_overflowed: bool,
    found_id: Option<String>,
    line_failed: bool,
}

impl ResponseIdScanner {
    fn finish_line(&mut self) -> Option<String> {
        if self.capturing_id_prim && !self.id_overflowed && self.found_id.is_none() {
            self.finalize_id_token();
        }
        let out = self.found_id.take();
        *self = Self::default();
        out
    }

    fn finalize_id_token(&mut self) {
        if !self.id_overflowed && !self.id_raw.is_empty() {
            if let Ok(req_id) = serde_json::from_slice::<rmcp::model::RequestId>(&self.id_raw) {
                self.found_id = serde_json::to_string(&req_id).ok();
            }
        }
        self.id_raw.clear();
        self.capturing_id_str = false;
        self.capturing_id_prim = false;
        self.after_id_key = false;
    }

    fn push_id_byte(&mut self, b: u8) {
        if self.id_raw.len() < MAX_TRACKED_JSONRPC_ID_BYTES {
            self.id_raw.push(b);
        } else {
            self.id_raw.clear();
            self.id_overflowed = true;
        }
    }

    fn feed_byte(&mut self, b: u8) -> Option<String> {
        if b == b'\n' {
            return self.finish_line();
        }
        if self.found_id.is_some() || self.line_failed {
            return None;
        }

        if self.capturing_id_str {
            self.push_id_byte(b);
            if self.escaped {
                self.escaped = false;
            } else if b == b'\\' {
                self.escaped = true;
            } else if b == b'"' {
                self.in_str = false;
                self.finalize_id_token();
            }
            return None;
        }

        if self.capturing_id_prim && !self.id_raw.is_empty() {
            if matches!(b, b',' | b'}' | b' ' | b'\t' | b'\r') {
                self.finalize_id_token();
                // Fall through so `,` or `}` updates top-level object state cleanly!
            } else {
                self.push_id_byte(b);
                return None;
            }
        }

        if self.in_str {
            if let Some(ref mut key_buf) = self.reading_key {
                if self.escaped {
                    if key_buf.len() <= 8 {
                        key_buf.push(b);
                    }
                    self.escaped = false;
                } else if b == b'\\' {
                    if key_buf.len() <= 8 {
                        key_buf.push(b);
                    }
                    self.escaped = true;
                } else if b == b'"' {
                    let is_id = key_buf.as_slice() == b"id";
                    self.reading_key = None;
                    self.in_str = false;
                    self.expect_key_at_depth1 = false;
                    if is_id {
                        self.after_id_key = true;
                    }
                } else if key_buf.len() <= 8 {
                    key_buf.push(b);
                }
            } else if self.escaped {
                self.escaped = false;
            } else if b == b'\\' {
                self.escaped = true;
            } else if b == b'"' {
                self.in_str = false;
            }
            return None;
        }

        if matches!(b, b' ' | b'\t' | b'\r') {
            return None;
        }

        if self.after_id_key {
            if b == b':' {
                self.after_id_key = false;
                self.capturing_id_prim = true;
                return None;
            }
            self.after_id_key = false;
        }

        if self.capturing_id_prim && self.id_raw.is_empty() {
            if b == b'"' {
                self.capturing_id_prim = false;
                self.capturing_id_str = true;
                self.in_str = true;
                self.push_id_byte(b'"');
                return None;
            } else if matches!(b, b'{' | b'[') {
                self.capturing_id_prim = false;
            } else {
                self.push_id_byte(b);
                return None;
            }
        }

        match b {
            b'{' => {
                if self.depth == 0 {
                    self.depth = 1;
                    self.expect_key_at_depth1 = true;
                } else {
                    self.depth = self.depth.saturating_add(1);
                }
            }
            b'[' => {
                if self.depth == 0 {
                    self.line_failed = true;
                } else {
                    self.depth = self.depth.saturating_add(1);
                }
            }
            b'}' | b']' => {
                self.depth = self.depth.saturating_sub(1);
                self.expect_key_at_depth1 = false;
            }
            b',' => {
                if self.depth == 1 {
                    self.expect_key_at_depth1 = true;
                }
            }
            b'"' => {
                self.in_str = true;
                if self.depth == 1 && self.expect_key_at_depth1 {
                    self.reading_key = Some(Vec::with_capacity(4));
                }
            }
            _ => {
                if self.depth == 0 {
                    self.line_failed = true;
                }
            }
        }
        None
    }
}

struct GuardedWriter<W> {
    inner: W,
    guard: Arc<LazyTransportGuard>,
    err_fired: bool,
    id_scanner: ResponseIdScanner,
    unflushed_response_ids: Vec<String>,
    has_unflushed_bytes: bool,
}

impl<W> GuardedWriter<W> {
    fn new(inner: W, guard: Arc<LazyTransportGuard>) -> Self {
        Self {
            inner,
            guard,
            err_fired: false,
            id_scanner: ResponseIdScanner::default(),
            unflushed_response_ids: Vec::new(),
            has_unflushed_bytes: false,
        }
    }

    fn check_aborted(&mut self) -> Option<std::io::Error> {
        if self.guard.abort_writes.load(std::sync::atomic::Ordering::Acquire) {
            if !self.guard.shutdown_aborted_writes.load(std::sync::atomic::Ordering::Acquire) {
                self.guard
                    .record_first_error("MCP stdout response drain timed out (incomplete output)".to_owned());
            }
            Some(std::io::Error::new(std::io::ErrorKind::TimedOut, "MCP stdout write timed out"))
        } else {
            None
        }
    }

    fn observe_written_bytes(&mut self, written: &[u8]) {
        if !written.is_empty() {
            self.has_unflushed_bytes = true;
        }
        for &b in written {
            if let Some(id_key) = self.id_scanner.feed_byte(b) {
                self.unflushed_response_ids.push(id_key);
            }
        }
    }

    fn track_poll<T>(
        &mut self,
        cx: &mut std::task::Context<'_>,
        poll: &std::task::Poll<std::io::Result<T>>,
        still_pending_bytes: bool,
    ) {
        match poll {
            std::task::Poll::Pending => {
                self.guard.writer_pending.store(true, std::sync::atomic::Ordering::Release);
                *self.guard.blocked_writer_waker.lock().unwrap() = Some(cx.waker().clone());
                self.guard.note_write_blocked();
            }
            std::task::Poll::Ready(Ok(_)) => {
                let pending = still_pending_bytes || self.has_unflushed_bytes;
                self.guard.writer_pending.store(pending, std::sync::atomic::Ordering::Release);
                self.guard.note_write_progress(still_pending_bytes);
            }
            std::task::Poll::Ready(Err(e)) => {
                self.guard.writer_pending.store(false, std::sync::atomic::Ordering::Release);
                self.guard.note_write_progress(false);
                if !self.err_fired {
                    self.err_fired = true;
                    self.guard.on_stdout_error(e);
                }
            }
        }
    }
}

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for GuardedWriter<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.as_mut().get_mut();
        if !buf.is_empty() {
            this.guard.writer_pending.store(true, std::sync::atomic::Ordering::Release);
        }
        if let Some(err) = this.check_aborted() {
            return std::task::Poll::Ready(Err(err));
        }
        let poll = std::pin::Pin::new(&mut this.inner).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = &poll {
            if *n > 0 {
                this.observe_written_bytes(&buf[..*n]);
            }
        }
        let partial = matches!(&poll, std::task::Poll::Ready(Ok(n)) if *n < buf.len());
        this.track_poll(cx, &poll, partial);
        poll
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        if let Some(err) = this.check_aborted() {
            return std::task::Poll::Ready(Err(err));
        }
        let poll = std::pin::Pin::new(&mut this.inner).poll_flush(cx);
        if matches!(&poll, std::task::Poll::Ready(Ok(()))) {
            this.has_unflushed_bytes = false;
            if !this.unflushed_response_ids.is_empty() {
                this.guard.record_flushed_response_ids(&this.unflushed_response_ids);
                this.unflushed_response_ids.clear();
            }
        }
        this.track_poll(cx, &poll, false);
        poll
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        if let Some(err) = this.check_aborted() {
            return std::task::Poll::Ready(Err(err));
        }
        let poll = std::pin::Pin::new(&mut this.inner).poll_shutdown(cx);
        if matches!(&poll, std::task::Poll::Ready(Ok(()))) {
            this.has_unflushed_bytes = false;
            if !this.unflushed_response_ids.is_empty() {
                this.guard.record_flushed_response_ids(&this.unflushed_response_ids);
                this.unflushed_response_ids.clear();
            }
        }
        this.track_poll(cx, &poll, false);
        poll
    }
}

const POST_EOF_RESPONSE_DRAIN_BUDGET: Duration = Duration::from_secs(2);
const ACTIVE_STDOUT_WRITE_STALL_BUDGET: Duration = Duration::from_secs(10);

async fn serve_lazy_io<R, W>(
    server: CuaServer,
    raw_in: R,
    raw_out: W,
    guard: Arc<LazyTransportGuard>,
    drain_budget: Duration,
    write_stall_budget: Duration,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::AsyncReadExt;

    // Pump stdin independently with bounded buffering (32 * 8 KiB = 256 KiB, zero extra OS
    // threads or sockets!) while selecting on `pump_stop_rx` so a full queue behind a stalled
    // stdout writer breaks out promptly once `write_stall_budget` fires!
    let (in_tx, in_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    let guard_in = guard.clone();
    let mut watched_in = EofWatchReader::new(raw_in, move |end, err_opt| match end {
        StdinEnd::Eof => guard_in.on_stdin_eof(),
        StdinEnd::Error => {
            if let Some(msg) = err_opt {
                guard_in.on_stdin_error(msg);
            }
        }
    });
    let mut pump_stop = guard.pump_stop_rx.clone();
    let pump_handle = tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            if *pump_stop.borrow() {
                break;
            }
            let read_res = tokio::select! {
                biased;
                _ = wait_watch_true(&mut pump_stop) => break,
                r = watched_in.read(&mut chunk) => r,
            };
            match read_res {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = chunk[..n].to_vec();
                    tokio::select! {
                        biased;
                        _ = wait_watch_true(&mut pump_stop) => break,
                        s = in_tx.send(data) => {
                            if s.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    let running_ct_slot: Arc<Mutex<Option<rmcp::service::RunningServiceCancellationToken>>> =
        Arc::new(Mutex::new(None));
    let ct_slot_watchdog = running_ct_slot.clone();
    let guard_watchdog = guard.clone();
    let mut eof_rx = guard.eof_rx.clone();
    let mut watchdog_stop = guard.watchdog_stop_rx.clone();
    let watchdog_handle = tokio::spawn(async move {
        let mut eof_deadline: Option<tokio::time::Instant> = None;
        loop {
            if *watchdog_stop.borrow() {
                return;
            }
            if eof_deadline.is_none() && *eof_rx.borrow_and_update() {
                eof_deadline = Some(tokio::time::Instant::now() + drain_budget);
            }
            if let Some(edl) = eof_deadline {
                if tokio::time::Instant::now() >= edl {
                    let _ = guard_watchdog.on_eof_drain_deadline_expired();
                    if let Some(ct) = ct_slot_watchdog.lock().unwrap().take() {
                        ct.cancel();
                    }
                    return;
                }
            }
            let notified = guard_watchdog.write_stall_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if guard_watchdog.is_write_still_stalled(write_stall_budget) {
                guard_watchdog
                    .abort_stalled_transport("MCP stdout write stalled without progress (incomplete output)");
                if let Some(ct) = ct_slot_watchdog.lock().unwrap().take() {
                    ct.cancel();
                }
                return;
            }
            let write_dl = guard_watchdog.current_write_stall_deadline(write_stall_budget);
            let next_dl = match (eof_deadline, write_dl) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            tokio::select! {
                biased;
                _ = wait_watch_true(&mut watchdog_stop) => return,
                _ = async {
                    if eof_deadline.is_none() {
                        let _ = eof_rx.changed().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                _ = &mut notified => {}
                _ = async {
                    match next_dl {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
    });

    // Stack-owned RAII Drop guard (NEVER stored inside `guard`!) so dropping/aborting `serve_lazy_io`
    // immediately aborts both `pump_handle` and `watchdog_handle` and releases `raw_in`!
    let mut tasks_guard = TransportTasksGuard {
        pump_stop_tx: guard.pump_stop_tx.clone(),
        watchdog_stop_tx: guard.watchdog_stop_tx.clone(),
        pump_handle: Some(pump_handle),
        watchdog_handle: Some(watchdog_handle),
    };

    let drive_res: anyhow::Result<()> = async {
        let mut stdin = tokio::io::BufReader::new(ChannelInputReader::new(in_rx));
        let mut stdout = GuardedWriter::new(raw_out, guard.clone());
        let first_line = match preflight_initialize(&mut stdin, &mut stdout).await {
            Ok(Some(line)) => line,
            Ok(None) => return Ok(()),
            Err(e) => {
                if guard.shutdown_aborted_writes.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(());
                }
                return Err(e);
            }
        };
        let chained = tokio::io::AsyncReadExt::chain(std::io::Cursor::new(first_line.into_bytes()), stdin);
        let reader = AtomicLineJsonRpcReader::new(chained, Some(guard.clone()));
        let running = match server.serve((reader, stdout)).await {
            Ok(r) => r,
            Err(e) => {
                if guard.shutdown_aborted_writes.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(());
                }
                return Err(e.into());
            }
        };
        let ct = running.cancellation_token();
        let abort_notified = guard.abort_notify.notified();
        tokio::pin!(abort_notified);
        abort_notified.as_mut().enable();
        if guard.abort_writes.load(std::sync::atomic::Ordering::Acquire) {
            ct.cancel();
        } else {
            *running_ct_slot.lock().unwrap() = Some(ct);
            if guard.abort_writes.load(std::sync::atomic::Ordering::Acquire) {
                if let Some(taken) = running_ct_slot.lock().unwrap().take() {
                    taken.cancel();
                }
            }
        }
        let wait_fut = running.waiting();
        tokio::pin!(wait_fut);
        let quit_opt = tokio::select! {
            biased;
            q = &mut wait_fut => Some(q?),
            _ = async {
                if !guard.abort_writes.load(std::sync::atomic::Ordering::Acquire) {
                    abort_notified.await;
                }
            } => {
                if let Some(taken) = running_ct_slot.lock().unwrap().take() {
                    taken.cancel();
                }
                guard.wake_blocked_writer();
                match tokio::time::timeout(Duration::from_millis(120), &mut wait_fut).await {
                    Ok(q) => Some(q?),
                    Err(_) => None,
                }
            }
        };
        if !guard.shutdown_aborted_writes.load(std::sync::atomic::Ordering::Acquire)
            && (quit_opt.is_none()
                || (matches!(quit_opt, Some(rmcp::service::QuitReason::Cancelled))
                    && guard.abort_writes.load(std::sync::atomic::Ordering::Acquire))
                || guard.has_incomplete_drain())
        {
            guard.record_first_error(
                "MCP stdout response drain timed out after stdin EOF (incomplete output)".to_owned(),
            );
        }
        Ok(())
    }
    .await;

    tasks_guard.stop_and_join().await;
    drive_res
}

async fn wait_watch_true(rx: &mut tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn serve(server: CuaServer) -> anyhow::Result<()> {
    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let Some(first_line) = preflight_initialize(&mut stdin, &mut stdout).await? else {
        return Ok(());
    };
    let chained = tokio::io::AsyncReadExt::chain(std::io::Cursor::new(first_line.into_bytes()), stdin);
    let reader = AtomicLineJsonRpcReader::new(chained, None);
    let running = server.serve((reader, stdout)).await?;
    running.waiting().await?;
    Ok(())
}

async fn read_preflight_line_bounded<R>(reader: &mut R, max_bytes: usize) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;
    let mut buf: Vec<u8> = Vec::new();
    let mut oversized = false;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            if oversized {
                return Ok(Some("\x00oversized_jsonrpc_line".to_owned()));
            }
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(
                String::from_utf8(buf).unwrap_or_else(|_| "\x00invalid_utf8_jsonrpc_line".to_owned()),
            ));
        }
        if let Some(nl_pos) = avail.iter().position(|&b| b == b'\n') {
            if !oversized {
                if buf.len() + nl_pos <= max_bytes {
                    buf.extend_from_slice(&avail[..=nl_pos]);
                } else {
                    buf.clear();
                    oversized = true;
                }
            }
            reader.consume(nl_pos + 1);
            if oversized {
                return Ok(Some("\x00oversized_jsonrpc_line\n".to_owned()));
            }
            return Ok(Some(
                String::from_utf8(buf).unwrap_or_else(|_| "\x00invalid_utf8_jsonrpc_line\n".to_owned()),
            ));
        }
        let len = avail.len();
        if !oversized {
            if buf.len() + len <= max_bytes {
                buf.extend_from_slice(avail);
            } else {
                buf.clear();
                oversized = true;
            }
        }
        reader.consume(len);
    }
}

async fn preflight_initialize<R, W>(reader: &mut R, writer: &mut W) -> anyhow::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;

    loop {
        let Some(line) = read_preflight_line_bounded(reader, MAX_JSONRPC_INPUT_LINE_BYTES).await? else {
            return Ok(None);
        };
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
        assert_eq!(
            init.as_deref(),
            Some("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{}}\n")
        );
        let out = String::from_utf8(writer).unwrap();
        let resp: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn eof_watch_reader_ignores_zero_capacity_reads_and_distinguishes_eof_vs_error() {
        use super::{EofWatchReader, StdinEnd};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };
        use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

        let events = Arc::new(Mutex::new(Vec::<StdinEnd>::new()));
        let fires = Arc::new(AtomicUsize::new(0));
        let fires_cb = fires.clone();
        let events_cb = events.clone();
        let mut reader = EofWatchReader::new(std::io::Cursor::new(b"hi".to_vec()), move |end, _err| {
            fires_cb.fetch_add(1, Ordering::AcqRel);
            events_cb.lock().unwrap().push(end);
        });

        let waker = futures_task_noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let mut empty = [];
        let mut zero_buf = ReadBuf::new(&mut empty);
        assert!(std::pin::Pin::new(&mut reader).poll_read(&mut cx, &mut zero_buf).is_ready());
        assert_eq!(fires.load(Ordering::Acquire), 0, "zero-capacity read falsely triggered EOF!");

        let mut one = [0u8; 2];
        reader.read_exact(&mut one).await.unwrap();
        assert_eq!(&one, b"hi");
        assert_eq!(fires.load(Ordering::Acquire), 0);

        let mut eof_probe = [0u8; 4];
        assert_eq!(reader.read(&mut eof_probe).await.unwrap(), 0);
        assert_eq!(fires.load(Ordering::Acquire), 1);
        assert_eq!(*events.lock().unwrap(), vec![StdinEnd::Eof]);
        assert_eq!(reader.read(&mut eof_probe).await.unwrap(), 0);
        assert_eq!(fires.load(Ordering::Acquire), 1, "EOF callback must fire only once");

        struct ErrReader;
        impl AsyncRead for ErrReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "boom")))
            }
        }
        let err_events = Arc::new(Mutex::new(Vec::<StdinEnd>::new()));
        let err_cb = err_events.clone();
        let mut err_reader = EofWatchReader::new(ErrReader, move |end, err_opt: Option<String>| {
            assert!(err_opt.is_some());
            err_cb.lock().unwrap().push(end);
        });
        assert!(err_reader.read(&mut eof_probe).await.is_err());
        assert_eq!(*err_events.lock().unwrap(), vec![StdinEnd::Error]);
    }

    #[tokio::test]
    async fn lazy_transport_handles_backpressure_half_close_queued_input_read_error_and_epipe() {
        use super::serve_stdio_lazy_with_io;
        use crate::lazy_private::{LazyPrivateBackend, LazyPrivateConfig};
        use kmscua_desktop::session::SessionPolicy;
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};

        let make_lazy = || {
            let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
            cfg.libdir_override = Some(std::ffi::OsString::from("/tmp/nonexistent-kmscua-b6-helpers"));
            let lazy = Arc::new(LazyPrivateBackend::new(cfg));
            let pol = SessionPolicy::resolve(&*lazy);
            (lazy, pol)
        };

        // 1. Half-close (stdin EOF) under severe stdout backpressure (`duplex(64)`): client delays
        // draining stdout for 120 ms after closing stdin -> all pipelined responses still flush intact!
        {
            let (lazy, pol) = make_lazy();
            let (mut client_w, srv_r) = tokio::io::duplex(4096);
            let (srv_w, mut client_r) = tokio::io::duplex(64);
            let srv_task = tokio::spawn(async move {
                serve_stdio_lazy_with_io(srv_r, srv_w, lazy, pol, Some(320), false).await
            });
            let reqs = concat!(
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"b6\",\"version\":\"1\"}}}\n",
                "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
                "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
                "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\",\"params\":{}}\n",
            );
            client_w.write_all(reqs.as_bytes()).await.unwrap();
            drop(client_w); // Immediate half-close while `srv_w` is stalled on 64-byte backpressure!
            tokio::time::sleep(Duration::from_millis(120)).await;
            let mut out = String::new();
            client_r.read_to_string(&mut out).await.unwrap();
            srv_task.await.unwrap().expect("backpressured half-close should succeed");
            let lines: Vec<serde_json::Value> =
                out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            assert_eq!(lines.len(), 3, "lost pipelined responses under backpressure: {out}");
            assert_eq!(lines[0]["id"], 1);
            assert_eq!(lines[1]["id"], 2);
            assert_eq!(lines[2]["id"], 3);
        }

        // 2. Post-initialize stdin read error surfaces as `Err` instead of being masked by rmcp!
        {
            struct FailAfterInitReader {
                init_bytes: Vec<u8>,
                pos: usize,
            }
            impl AsyncRead for FailAfterInitReader {
                fn poll_read(
                    mut self: std::pin::Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                    buf: &mut ReadBuf<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    if self.pos < self.init_bytes.len() {
                        let n = buf.remaining().min(self.init_bytes.len() - self.pos);
                        buf.put_slice(&self.init_bytes[self.pos..self.pos + n]);
                        self.pos += n;
                        std::task::Poll::Ready(Ok(()))
                    } else {
                        std::task::Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "injected post-init stdin error",
                        )))
                    }
                }
            }
            let (lazy, pol) = make_lazy();
            let init_payload = concat!(
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"b6\",\"version\":\"1\"}}}\n",
                "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
            );
            let rdr = FailAfterInitReader { init_bytes: init_payload.as_bytes().to_vec(), pos: 0 };
            let (srv_w, _client_r) = tokio::io::duplex(4096);
            let err = tokio::time::timeout(
                Duration::from_secs(2),
                serve_stdio_lazy_with_io(rdr, srv_w, lazy, pol, Some(320), false),
            )
            .await
            .expect("read error hung")
            .expect_err("post-initialize read error must return Err");
            assert!(err.to_string().contains("injected post-init stdin error"), "{err:#}");
        }

        // 3. Stdout BrokenPipe (`EPIPE`) with stdin held open tears down immediately and returns `Err`!
        {
            let (lazy, pol) = make_lazy();
            let (mut client_w, srv_r) = tokio::io::duplex(4096);
            let (srv_w, mut client_r) = tokio::io::duplex(4096);
            let srv_task = tokio::spawn(async move {
                serve_stdio_lazy_with_io(srv_r, srv_w, lazy, pol, Some(320), false).await
            });
            client_w
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"b6\",\"version\":\"1\"}}}\n",
                )
                .await
                .unwrap();
            let mut buf = [0u8; 1024];
            let n = client_r.read(&mut buf).await.unwrap();
            assert!(n > 0);
            // Drop stdout reader while keeping `client_w` (stdin) OPEN!
            drop(client_r);
            client_w
                .write_all(
                    concat!(
                        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
                        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let ep_err = tokio::time::timeout(Duration::from_secs(2), srv_task)
                .await
                .expect("EPIPE with open stdin hung server!")
                .unwrap()
                .expect_err("stdout EPIPE must return Err");
            assert!(ep_err.to_string().contains("MCP stdout write failed"), "{ep_err:#}");
            drop(client_w);
        }

        // 4. R2 B6: Undrained small stdout (`duplex(32)`) + half-closed stdin MUST still detect EOF
        // and terminate with an incomplete-output error BOTH during preflight AND post-init
        // (including when rmcp's inline `async_rw` parse-error send blocks on stdout)!
        {
            use super::serve_stdio_lazy_with_io_and_budget;

            // 4a. Undrained preflight write (`server/discover`) + half-closed stdin:
            let (lazy_pre, pol_pre) = make_lazy();
            let (mut cw_pre, sr_pre) = tokio::io::duplex(4096);
            let (sw_pre, _cr_pre_undrained) = tokio::io::duplex(16);
            let srv_pre = tokio::spawn(async move {
                serve_stdio_lazy_with_io_and_budget(
                    sr_pre,
                    sw_pre,
                    lazy_pre,
                    pol_pre,
                    Some(320),
                    false,
                    Duration::from_millis(120),
                )
                .await
            });
            cw_pre
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\",\"params\":{}}\n")
                .await
                .unwrap();
            drop(cw_pre);
            let pre_err = tokio::time::timeout(Duration::from_secs(2), srv_pre)
                .await
                .expect("undrained preflight write hung on stdin EOF!")
                .unwrap()
                .expect_err("undrained preflight write after EOF must report incomplete output");
            assert!(
                pre_err.to_string().contains("incomplete output")
                    || pre_err.to_string().contains("timed out"),
                "{pre_err:#}"
            );

            // 4b. Post-init inline malformed-JSON parse-error write blocked on undrained `duplex(24)` + half-closed stdin:
            let (lazy_mal, pol_mal) = make_lazy();
            let (mut cw_mal, sr_mal) = tokio::io::duplex(4096);
            let (sw_mal, mut cr_mal) = tokio::io::duplex(24);
            let srv_mal = tokio::spawn(async move {
                serve_stdio_lazy_with_io_and_budget(
                    sr_mal,
                    sw_mal,
                    lazy_mal,
                    pol_mal,
                    Some(320),
                    false,
                    Duration::from_millis(120),
                )
                .await
            });
            cw_mal
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"b6\",\"version\":\"1\"}}}\n",
                )
                .await
                .unwrap();
            // Drain ONLY the initialize response (bounded by timeout), then leave `cr_mal` undrained!
            let mut line_buf = Vec::new();
            let mut b1 = [0u8; 1];
            tokio::time::timeout(Duration::from_secs(2), async {
                while cr_mal.read(&mut b1).await.unwrap() == 1 {
                    line_buf.push(b1[0]);
                    if b1[0] == b'\n' {
                        break;
                    }
                }
            })
            .await
            .expect("timed out reading initialize response");
            // Send malformed input (which triggers rmcp's inline `async_rw` parse-error send > 24 bytes)
            // AND immediately half-close stdin!
            cw_mal
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n{malformed-json-1\n{malformed-json-2\n",
                )
                .await
                .unwrap();
            drop(cw_mal);
            let mal_err = tokio::time::timeout(Duration::from_secs(2), srv_mal)
                .await
                .expect("inline parse-error write with blocked stdout prevented stdin EOF detection!")
                .unwrap()
                .expect_err("undrained post-init write on drain timeout must report incomplete output");
            assert!(
                mal_err.to_string().contains("incomplete output")
                    || mal_err.to_string().contains("timed out"),
                "{mal_err:#}"
            );

            // 4c. R3 Blocker 2 exact reproduction: confirmed blocked preflight stdout writer +
            // >32 separate queued stdin chunks filling the 32-slot channel + client half-close!
            struct ShortChunkReader {
                chunks_left: usize,
            }
            impl AsyncRead for ShortChunkReader {
                fn poll_read(
                    mut self: std::pin::Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                    buf: &mut ReadBuf<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    if self.chunks_left == 45 {
                        self.chunks_left -= 1;
                        let first =
                            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\",\"params\":{}}\n";
                        buf.put_slice(first);
                        std::task::Poll::Ready(Ok(()))
                    } else if self.chunks_left > 0 {
                        self.chunks_left -= 1;
                        buf.put_slice(
                            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{}}\n",
                        );
                        std::task::Poll::Ready(Ok(()))
                    } else {
                        std::task::Poll::Ready(Ok(()))
                    }
                }
            }
            struct BlockedNotifyWriter {
                blocked: Arc<tokio::sync::Notify>,
            }
            impl tokio::io::AsyncWrite for BlockedNotifyWriter {
                fn poll_write(
                    self: std::pin::Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                    _buf: &[u8],
                ) -> std::task::Poll<std::io::Result<usize>> {
                    self.blocked.notify_waiters();
                    std::task::Poll::Pending
                }
                fn poll_flush(
                    self: std::pin::Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    std::task::Poll::Pending
                }
                fn poll_shutdown(
                    self: std::pin::Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    std::task::Poll::Ready(Ok(()))
                }
            }
            let (lazy_fullq, pol_fullq) = make_lazy();
            let writer_blocked = Arc::new(tokio::sync::Notify::new());
            let wb_clone = writer_blocked.clone();
            let srv_fullq = tokio::spawn(async move {
                super::serve_stdio_lazy_with_io_and_budgets(
                    ShortChunkReader { chunks_left: 45 },
                    BlockedNotifyWriter { blocked: wb_clone },
                    lazy_fullq,
                    pol_fullq,
                    Some(320),
                    false,
                    Duration::from_millis(500),
                    Duration::from_millis(120),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(1), writer_blocked.notified())
                .await
                .expect("BlockedNotifyWriter never reached poll_write");
            let fullq_err = tokio::time::timeout(Duration::from_secs(2), srv_fullq)
                .await
                .expect(">32 queued reads behind blocked writer hung waiting for EOF!")
                .unwrap()
                .expect_err("stalled stdout writer with >32 queued reads must return Err");
            assert!(
                fullq_err.to_string().contains("incomplete output")
                    || fullq_err.to_string().contains("stalled"),
                "{fullq_err:#}"
            );
        }

        // 7. R4 SF4 + Nit #2:
        // (a) Custom post-init method (`rmcp` echoes `"id": 77` with `-32601 Method not found`)
        // AND malformed post-init JSON (`rmcp` emits `-32700` parse error omitting `"id"`) both
        // drain and finish with `Ok(())` on clean EOF (all reads & joins bounded);
        // (b) Actual >8.5 MiB response frame carrying a 5 KiB multibyte UTF-8 string ID written in
        // odd 1013-byte chunks clears `pending_request_ids` on `flush()`!
        {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let (mut c_in, s_in) = tokio::io::duplex(16 * 1024);
            let (s_out, c_out) = tokio::io::duplex(64 * 1024);
            let (lazy_unk, pol_unk) = make_lazy();
            let srv_unk = tokio::spawn(async move {
                super::serve_stdio_lazy_with_io(s_in, s_out, lazy_unk, pol_unk, Some(320), false).await
            });
            let mut lines_unk = BufReader::new(c_out).lines();
            let init_lines = concat!(
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"unk\",\"version\":\"1\"}}}\n",
                "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
            );
            c_in.write_all(init_lines.as_bytes()).await.unwrap();
            c_in.flush().await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), lines_unk.next_line())
                .await
                .unwrap()
                .unwrap()
                .expect("init reply");
            c_in.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":77,\"method\":\"custom/unknown_probe\",\"params\":{}}\n",
            )
            .await
            .unwrap();
            c_in.flush().await.unwrap();
            let unk_reply = tokio::time::timeout(Duration::from_secs(2), lines_unk.next_line())
                .await
                .unwrap()
                .unwrap()
                .expect("custom method error reply");
            let unk_v: serde_json::Value = serde_json::from_str(&unk_reply).unwrap();
            assert_eq!(unk_v["id"], serde_json::json!(77), "{unk_reply}");
            assert_eq!(unk_v["error"]["code"], serde_json::json!(-32601), "{unk_reply}");

            c_in.write_all(b"{malformed_json_line\n").await.unwrap();
            c_in.flush().await.unwrap();
            let parse_reply = tokio::time::timeout(Duration::from_secs(2), lines_unk.next_line())
                .await
                .unwrap()
                .unwrap()
                .expect("parse error reply");
            let parse_v: serde_json::Value = serde_json::from_str(&parse_reply).unwrap();
            assert!(parse_v.get("id").is_none_or(|v| v.is_null()), "{parse_reply}");
            assert_eq!(parse_v["error"]["code"], serde_json::json!(-32700), "{parse_reply}");

            drop(c_in);
            while tokio::time::timeout(Duration::from_secs(2), lines_unk.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_some()
            {}
            tokio::time::timeout(Duration::from_secs(2), srv_unk)
                .await
                .expect("unknown/malformed post-init join timed out")
                .unwrap()
                .expect("unknown/malformed post-init call falsely poisoned EOF drain!");

            // Stream an actual >8.5 MiB response with a >5 KiB multibyte UTF-8 string ID in odd
            // 1013-byte chunks (splitting 4-byte UTF-8 codepoints across chunk boundaries) through
            // `GuardedWriter` + `flush()`, verifying `pending_request_ids` clears to empty!
            let (lazy_big, _) = make_lazy();
            let backend_big: Arc<dyn kmscua_desktop::Backend> = lazy_big.clone();
            let (stx, _srx) = tokio::sync::watch::channel(false);
            let guard_big = Arc::new(super::LazyTransportGuard::new(
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                stx,
                lazy_big,
                backend_big,
            ));
            let long_utf8_id = format!("req-{}-end", "🦀".repeat(1350));
            assert!(long_utf8_id.len() > 5400);
            let req_line = serde_json::json!({
                "jsonrpc": "2.0",
                "id": long_utf8_id,
                "method": "tools/list",
                "params": {}
            })
            .to_string();
            guard_big.record_incoming_request_line(req_line.as_bytes());
            assert!(guard_big.has_incomplete_drain(), "5 KiB UTF-8 request ID was not tracked!");

            let mut gw = super::GuardedWriter::new(tokio::io::sink(), guard_big.clone());
            let head = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"blob\":\"",
                serde_json::to_string(&long_utf8_id).unwrap()
            );
            let mut full_frame = Vec::with_capacity((8 << 20) + 600 * 1024);
            full_frame.extend_from_slice(head.as_bytes());
            full_frame.resize(full_frame.len() + (8 << 20) + (512 * 1024), b'A');
            full_frame.extend_from_slice(b"\"}}\n");
            assert!(
                serde_json::from_slice::<serde_json::Value>(&full_frame).is_ok(),
                "large response fixture must be valid JSON"
            );
            for odd_chunk in full_frame.chunks(1013) {
                gw.write_all(odd_chunk).await.unwrap();
            }
            assert!(guard_big.has_incomplete_drain(), "ID cleared before flush!");
            gw.flush().await.unwrap();
            assert!(
                !guard_big.has_incomplete_drain(),
                ">8.5 MiB response with >5 KiB UTF-8 ID stayed pending after flush!"
            );
        }

        // 8. R4 Blocker #2 + R4 SF3:
        // (a) Blocked preflight write (`server/discover`) AND blocked inline `rmcp` parse-error
        // write followed by stdin read `EIO` terminate promptly within budget AND preserve the
        // original stdin read error!
        // (b) Aborting the outer driver during idle preflight with `stdin` peer kept open
        // immediately aborts `pump_handle` and `watchdog_handle` (releasing server `stdin`!);
        // (c) Forced signal shutdown while a serving reply is blocked on stdout wakes the writer
        // and terminates within budget!
        {
            use std::future::Future;
            use tokio::io::{AsyncWrite, AsyncWriteExt};

            struct GateEioReader {
                payload: Vec<u8>,
                pos: usize,
                eio_rx: tokio::sync::oneshot::Receiver<()>,
                gate_fired: bool,
            }
            impl AsyncRead for GateEioReader {
                fn poll_read(
                    mut self: std::pin::Pin<&mut Self>,
                    cx: &mut std::task::Context<'_>,
                    buf: &mut ReadBuf<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    if self.pos < self.payload.len() {
                        let n = buf.remaining().min(self.payload.len() - self.pos);
                        buf.put_slice(&self.payload[self.pos..self.pos + n]);
                        self.pos += n;
                        return std::task::Poll::Ready(Ok(()));
                    }
                    if !self.gate_fired {
                        if std::pin::Pin::new(&mut self.eio_rx).poll(cx).is_pending() {
                            return std::task::Poll::Pending;
                        }
                        self.gate_fired = true;
                    }
                    std::task::Poll::Ready(Err(std::io::Error::other(
                        "injected stdin EIO after blocked write",
                    )))
                }
            }

            struct BlockedAfterN {
                allow_lines: usize,
                seen_newlines: usize,
                blocked: Arc<tokio::sync::Notify>,
            }
            impl AsyncWrite for BlockedAfterN {
                fn poll_write(
                    mut self: std::pin::Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                    buf: &[u8],
                ) -> std::task::Poll<std::io::Result<usize>> {
                    if self.seen_newlines < self.allow_lines {
                        self.seen_newlines += bytecount_newlines(buf);
                        return std::task::Poll::Ready(Ok(buf.len()));
                    }
                    self.blocked.notify_one();
                    std::task::Poll::Pending
                }
                fn poll_flush(
                    self: std::pin::Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    if self.seen_newlines <= self.allow_lines && self.allow_lines > 0 {
                        return std::task::Poll::Ready(Ok(()));
                    }
                    std::task::Poll::Pending
                }
                fn poll_shutdown(
                    self: std::pin::Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    std::task::Poll::Ready(Ok(()))
                }
            }
            fn bytecount_newlines(b: &[u8]) -> usize {
                b.iter().filter(|&&c| c == b'\n').count()
            }

            // (a1) Blocked preflight `server/discover` write + stdin EIO:
            let wb_pre = Arc::new(tokio::sync::Notify::new());
            let (eio_tx_pre, eio_rx_pre) = tokio::sync::oneshot::channel();
            let (lz_pre, pol_pre) = make_lazy();
            let wb_pre_c = wb_pre.clone();
            let srv_pre = tokio::spawn(async move {
                super::serve_stdio_lazy_with_io_and_budgets(
                    GateEioReader {
                        payload:
                            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\",\"params\":{}}\n"
                                .to_vec(),
                        pos: 0,
                        eio_rx: eio_rx_pre,
                        gate_fired: false,
                    },
                    BlockedAfterN { allow_lines: 0, seen_newlines: 0, blocked: wb_pre_c },
                    lz_pre,
                    pol_pre,
                    Some(320),
                    false,
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(1), wb_pre.notified())
                .await
                .expect("preflight discover never reached blocked poll_write");
            let _ = eio_tx_pre.send(());
            let pre_eio_err = tokio::time::timeout(Duration::from_secs(1), srv_pre)
                .await
                .expect("blocked preflight write + stdin EIO hung!")
                .unwrap()
                .expect_err("stdin EIO must fail serve_stdio_lazy");
            assert!(
                pre_eio_err.to_string().contains("injected stdin EIO after blocked write"),
                "lost original stdin error: {pre_eio_err:#}"
            );

            // (a2) Blocked inline `rmcp` parse-error write + stdin EIO:
            let wb_pe = Arc::new(tokio::sync::Notify::new());
            let (eio_tx_pe, eio_rx_pe) = tokio::sync::oneshot::channel();
            let (lz_pe, pol_pe) = make_lazy();
            let wb_pe_c = wb_pe.clone();
            let srv_pe = tokio::spawn(async move {
                super::serve_stdio_lazy_with_io_and_budgets(
                    GateEioReader {
                        payload: concat!(
                            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"pe\",\"version\":\"1\"}}}\n",
                            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
                            "{broken_post_init_json\n",
                        )
                        .as_bytes()
                        .to_vec(),
                        pos: 0,
                        eio_rx: eio_rx_pe,
                        gate_fired: false,
                    },
                    BlockedAfterN { allow_lines: 1, seen_newlines: 0, blocked: wb_pe_c },
                    lz_pe,
                    pol_pe,
                    Some(320),
                    false,
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                )
                .await
            });
            tokio::time::timeout(Duration::from_secs(1), wb_pe.notified())
                .await
                .expect("inline parse error never reached blocked poll_write");
            let _ = eio_tx_pe.send(());
            let pe_eio_err = tokio::time::timeout(Duration::from_secs(1), srv_pe)
                .await
                .expect("blocked inline parse-error write + stdin EIO hung!")
                .unwrap()
                .expect_err("stdin EIO must fail serve_stdio_lazy");
            assert!(
                pe_eio_err.to_string().contains("injected stdin EIO after blocked write"),
                "lost original stdin error: {pe_eio_err:#}"
            );

            // (b) Aborting pending driver during idle preflight with client stdin open MUST drop
            // `pump_handle` and `watchdog_handle` (closing the server duplex reader half!):
            let (mut keep_open_in, srv_idle_in) = tokio::io::duplex(1024);
            let (srv_idle_out, _keep_open_out) = tokio::io::duplex(1024);
            let (lz_abort, pol_abort) = make_lazy();
            let drv_abort = tokio::spawn(async move {
                super::serve_stdio_lazy_with_io(
                    srv_idle_in,
                    srv_idle_out,
                    lz_abort,
                    pol_abort,
                    Some(320),
                    false,
                )
                .await
            });
            tokio::time::sleep(Duration::from_millis(25)).await;
            drv_abort.abort();
            let _ = drv_abort.await;
            tokio::time::sleep(Duration::from_millis(25)).await;
            let write_after_abort = keep_open_in.write_all(b"{}\n").await;
            assert!(
                write_after_abort.is_err(),
                "aborted preflight driver leaked pump_handle holding server stdin open!"
            );

            // (c) Forced signal shutdown while a serving reply (`tools/list`) is blocked on stdout:
            let wb_sig = Arc::new(tokio::sync::Notify::new());
            let wb_sig_c = wb_sig.clone();
            let (lz_sig, pol_sig) = make_lazy();
            let sv_sig = super::CuaServer::new_lazy(lz_sig, pol_sig, 320, false);
            let shut_tx_sig = sv_sig.shutdown_tx.clone();
            let (mut cli_sig_in, srv_sig_in) = tokio::io::duplex(4096);
            let drv_sig = tokio::spawn(async move {
                super::serve_stdio_lazy_with_server(
                    sv_sig,
                    srv_sig_in,
                    BlockedAfterN { allow_lines: 1, seen_newlines: 0, blocked: wb_sig_c },
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                )
                .await
            });
            cli_sig_in
                .write_all(
                    concat!(
                        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"sig\",\"version\":\"1\"}}}\n",
                        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
                        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            cli_sig_in.flush().await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), wb_sig.notified())
                .await
                .expect("tools/list never reached blocked poll_write");
            let _ = shut_tx_sig.send(true);
            tokio::time::timeout(Duration::from_millis(800), drv_sig)
                .await
                .expect("forced signal shutdown hung on blocked rmcp reply writer!")
                .unwrap()
                .expect("forced signal shutdown should exit cleanly");

            // 9. R5 Blocker #3 + R6 Nit #3: Gated two-request concurrent reply vs partial buffered
            // request: hold Request A (`id: 10`) inside `call_tool` (`pre_observation_barrier`),
            // ONLY THEN send Request B's prefix (`id: 11`, `tools/list`, no `\n`), wait for
            // `partial_line_notify` directly from inside `AtomicLineJsonRpcReader::poll_read`,
            // release Request A and read A's complete `"id": 10` reply (forcing `rmcp` to cancel
            // its in-flight `receive()`!), then send B's suffix + `\n` + EOF -> both valid IDs
            // succeed with zero `-32700` parse error and clean EOF!
            let (lz_split, pol_split) = make_lazy();
            let sv_split = super::CuaServer::new_lazy(lz_split, pol_split, 320, false);
            let pre_ent_sp = Arc::new(tokio::sync::Notify::new());
            let pre_res_sp = Arc::new(tokio::sync::Notify::new());
            *sv_split.pre_observation_barrier.lock().unwrap() =
                Some(super::SpawnedButtonBarrier { entered: pre_ent_sp.clone(), resume: pre_res_sp.clone() });
            let partial_in_reader = Arc::new(tokio::sync::Notify::new());
            *sv_split.partial_line_notify.lock().unwrap() = Some(partial_in_reader.clone());
            let (mut cli_split_in, srv_split_in) = tokio::io::duplex(65536);
            let (srv_split_out, cli_split_out) = tokio::io::duplex(65536);
            let sv_split_drv = sv_split.clone();
            let drv_split = tokio::spawn(async move {
                super::serve_stdio_lazy_with_server(
                    sv_split_drv,
                    srv_split_in,
                    srv_split_out,
                    Duration::from_secs(3),
                    Duration::from_secs(3),
                )
                .await
            });

            cli_split_in
                .write_all(
                    concat!(
                        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"sp\",\"version\":\"1\"}}}\n",
                        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
                        "{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"unknown_hold_probe\",\"arguments\":{}}}\n",
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            cli_split_in.flush().await.unwrap();

            let mut out_lines = tokio::io::BufReader::new(cli_split_out);
            use tokio::io::AsyncBufReadExt;
            let mut l1 = String::new();
            tokio::time::timeout(Duration::from_secs(1), out_lines.read_line(&mut l1))
                .await
                .unwrap()
                .unwrap();
            let v1: serde_json::Value = serde_json::from_str(l1.trim()).unwrap();
            assert_eq!(v1["id"], 1, "unexpected init response: {v1}");

            tokio::time::timeout(Duration::from_secs(1), pre_ent_sp.notified())
                .await
                .expect("Request A never reached pre_observation_barrier");

            // Send Request B's partial prefix ONLY AFTER Request A is held, and wait until
            // `AtomicLineJsonRpcReader` itself acknowledges holding the partial line!
            cli_split_in.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/").await.unwrap();
            cli_split_in.flush().await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), partial_in_reader.notified())
                .await
                .expect("AtomicLineJsonRpcReader never acknowledged Request B's partial prefix");

            // Release Request A while Request B's prefix is buffered inside `AtomicLineJsonRpcReader`!
            *sv_split.pre_observation_barrier.lock().unwrap() = None;
            pre_res_sp.notify_one();

            let mut l2 = String::new();
            tokio::time::timeout(Duration::from_secs(1), out_lines.read_line(&mut l2))
                .await
                .expect("Request A reply never arrived")
                .unwrap();
            let v2: serde_json::Value = serde_json::from_str(l2.trim()).unwrap();
            assert_eq!(v2["id"], 10, "expected Request A id=10 reply, got: {v2}");

            // Now complete Request B + EOF!
            cli_split_in.write_all(b"list\",\"params\":{}}\n").await.unwrap();
            cli_split_in.flush().await.unwrap();
            drop(cli_split_in);
            let mut l3 = String::new();
            tokio::time::timeout(Duration::from_secs(1), out_lines.read_line(&mut l3))
                .await
                .expect("Request B reply never arrived")
                .unwrap();
            let v3: serde_json::Value = serde_json::from_str(l3.trim()).unwrap();
            assert_eq!(v3["id"], 11, "Request B prefix was lost across cancelled receive(): {v3}");
            assert!(
                v3["result"]["tools"].is_array(),
                "Request B tools/list failed or emitted parse error: {v3}"
            );

            tokio::time::timeout(Duration::from_secs(1), drv_split)
                .await
                .expect("split-request driver hung at EOF!")
                .unwrap()
                .expect("split-request driver failed clean EOF drain!");

            // 10. R6 SF1 + R6 Nit #1 + R7 Nits #1 & #2:
            // (a) Direct unit check on `read_preflight_line_bounded`: returns short overflow
            // sentinel without corrupting the intact following line;
            // (b) Oversized >8 MiB first line at preflight is bounded, emits a `-32700` parse
            // error, and recovers cleanly on the next valid `initialize`;
            // (c) Post-init form-feed (`\x0c`) prefixed request emits `-32700` without leaving a
            // phantom pending request ID at EOF;
            // (d) A >4 MiB (`4.125 MiB`) string request ID accepted by `AtomicLineJsonRpcReader`
            // is retired by `ResponseIdScanner` on flush so clean EOF succeeds!
            {
                let mut direct_in = Vec::with_capacity(256);
                direct_in.resize(200, b'Z');
                direct_in.extend_from_slice(b"\n{\"ok\":true}\n");
                let mut direct_br = tokio::io::BufReader::with_capacity(32, std::io::Cursor::new(direct_in));
                let first_ov = super::read_preflight_line_bounded(&mut direct_br, 64)
                    .await
                    .unwrap()
                    .expect("expected overflow marker line");
                assert_eq!(first_ov, "\x00oversized_jsonrpc_line\n");
                let second_ok = super::read_preflight_line_bounded(&mut direct_br, 64)
                    .await
                    .unwrap()
                    .expect("expected intact second line");
                assert_eq!(second_ok, "{\"ok\":true}\n");
                assert!(super::read_preflight_line_bounded(&mut direct_br, 64).await.unwrap().is_none());
            }

            let (mut cli_big_in, srv_big_in) = tokio::io::duplex(256 * 1024);
            let (srv_big_out, cli_big_out) = tokio::io::duplex(256 * 1024);
            let (lz_big_e2e, pol_big_e2e) = make_lazy();
            let drv_big_e2e = tokio::spawn(async move {
                super::serve_stdio_lazy_with_io_and_budgets(
                    srv_big_in,
                    srv_big_out,
                    lz_big_e2e,
                    pol_big_e2e,
                    Some(320),
                    false,
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                )
                .await
            });

            let id_over_4mib = "I".repeat((4 << 20) + 131_072);
            let req_over_4mib = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":\"{id_over_4mib}\",\"method\":\"tools/list\",\"params\":{{}}}}\n"
            );
            let writer_task = tokio::spawn(async move {
                // Stream >8 MiB oversized preflight line in 64 KiB chunks without allocating >64 KiB at once:
                let chunk_x = vec![b'X'; 65536];
                for _ in 0..130 {
                    cli_big_in.write_all(&chunk_x).await.unwrap();
                }
                cli_big_in.write_all(b"\n").await.unwrap();
                cli_big_in
                    .write_all(
                        concat!(
                            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"bigid\",\"version\":\"1\"}}}\n",
                            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n",
                            "\x0c{\"jsonrpc\":\"2.0\",\"id\":91,\"method\":\"tools/list\",\"params\":{}}\n",
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                cli_big_in.write_all(req_over_4mib.as_bytes()).await.unwrap();
                cli_big_in.flush().await.unwrap();
                drop(cli_big_in);
            });

            let mut big_out_lines = tokio::io::BufReader::new(cli_big_out);
            let mut bl1 = String::new();
            tokio::time::timeout(Duration::from_secs(3), big_out_lines.read_line(&mut bl1))
                .await
                .expect("oversized preflight parse error never arrived")
                .unwrap();
            let bv1: serde_json::Value = serde_json::from_str(bl1.trim()).unwrap();
            assert_eq!(bv1["error"]["code"], -32700, "expected -32700 on oversized preflight line: {bv1}");

            let mut bl2 = String::new();
            tokio::time::timeout(Duration::from_secs(2), big_out_lines.read_line(&mut bl2))
                .await
                .expect("post-oversized initialize reply never arrived")
                .unwrap();
            let bv2: serde_json::Value = serde_json::from_str(bl2.trim()).unwrap();
            assert_eq!(bv2["id"], 1, "expected recovery initialize reply id=1: {bv2}");

            let mut bl_ff = String::new();
            tokio::time::timeout(Duration::from_secs(2), big_out_lines.read_line(&mut bl_ff))
                .await
                .expect("form-feed parse error reply never arrived")
                .unwrap();
            let bv_ff: serde_json::Value = serde_json::from_str(bl_ff.trim()).unwrap();
            assert_eq!(bv_ff["error"]["code"], -32700, "expected -32700 on form-feed prefix: {bv_ff}");

            let mut bl3 = String::new();
            tokio::time::timeout(Duration::from_secs(3), big_out_lines.read_line(&mut bl3))
                .await
                .expect(">4 MiB ID tools/list reply never arrived")
                .unwrap();
            let bv3: serde_json::Value = serde_json::from_str(bl3.trim()).unwrap();
            assert_eq!(bv3["id"].as_str().map(str::len), Some(id_over_4mib.len()));
            assert!(bv3["result"]["tools"].is_array());

            writer_task.await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), drv_big_e2e)
                .await
                .expect(">4 MiB ID / form-feed driver hung at EOF")
                .unwrap()
                .expect(">4 MiB ID or form-feed malformed frame failed clean EOF!");
        }
    }

    fn futures_task_noop_waker() -> std::task::Waker {
        use std::task::{RawWaker, RawWakerVTable, Waker};
        unsafe fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        unsafe fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }
}

#[cfg(test)]
mod tests;
