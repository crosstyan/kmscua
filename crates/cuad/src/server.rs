//! Unix-socket request loop plus a capture worker thread.
//!
//! Input runs on the request thread (one request at a time, so actions never
//! interleave). Capture and recording run on a worker that owns the DRM
//! context: it answers screenshot requests over a channel and, while a
//! recording is active, grabs a frame on every tick between requests.

mod activity;
mod stream;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use kmscua_proto::{
    read_json_frame, write_frame, Header, PenPoint, ImageFormat, LayoutMonitor, RecordInfo, Rect, Request,
    Status,
};
use serde_json::json;

use crate::capture::Capturer;
use crate::input::Input;
use crate::recorder::{self, Codec, RecordOpts, Recorder};

/// None = detection still running; Some(None) = recording unavailable.
pub type CodecSlot = std::sync::Arc<std::sync::Mutex<Option<Option<Codec>>>>;

pub struct RecordConfig {
    pub codec: CodecSlot,
    pub dir: PathBuf,
    /// uid to chown finished recordings to (the socket owner), if any.
    pub owner_uid: Option<u32>,
    /// Record through the Jetson zero-copy backend (probed at startup);
    /// the GStreamer codec, if any, is the fallback.
    pub zero_copy: bool,
}

enum CaptureCmd {
    Export(Sender<Result<stream::Export>>),
    LayoutRev(Sender<u64>),
    /// Wake the worker even when idle so it can observe a settled cursor plane.
    Motion,
    Screenshot {
        cursor: bool,
        region: Option<Rect>,
        max_side: Option<u32>,
        format: ImageFormat,
        quality: Option<u8>,
        reply: Sender<Result<(serde_json::Value, Vec<u8>)>>,
    },
    Cursor(Sender<Result<serde_json::Value>>),
    Displays(Sender<Result<(serde_json::Value, u64)>>),
    Info(Sender<CaptureInfo>),
    /// Place the displays; answers the new desktop rect.
    SetLayout {
        monitors: Vec<LayoutMonitor>,
        reply: Sender<Result<Rect>>,
    },
    RecordStart {
        name: Option<String>,
        fps: u32,
        max_side: u32,
        bitrate_kbps: u32,
        max_seconds: u32,
        cursor: bool,
        reply: Sender<Result<RecordInfo>>,
    },
    RecordStop(Sender<Result<RecordInfo>>),
    RecordStatus(Sender<RecordInfo>),
}

struct CaptureInfo {
    gpu_driver: Option<String>,
    cursor_supported: bool,
    record_codec: Option<String>,
    layout: Option<String>,
}

/// Set by the capture thread when a hotplug changed the desktop rect; the
/// request thread picks it up before its next input request and resizes the
/// pointer. A slot rather than a message so input never waits on capture.
type DesktopUpdate = Arc<Mutex<Option<Rect>>>;

struct CaptureWorker {
    layout_rev: u64,
    capture: Capturer,
    rec: RecordConfig,
    recorder: Option<Recorder>,
    last_info: Option<RecordInfo>,
    desktop_update: DesktopUpdate,
}

impl CaptureWorker {
    /// Re-enumerate after a hotplug. Not while recording: the recorder's
    /// frame size is fixed, so the change waits until it stops.
    fn hotplug(&mut self) -> u64 {
        // Zero withholds the live revision whenever the current placement
        // cannot be verified. Legacy captures still use the last good layout.
        if self.recorder.as_ref().is_some_and(Recorder::is_running) {
            return 0;
        }
        match self.capture.check_hotplug() {
            Ok(true) => {
                self.layout_rev += 1;
                if let Ok(d) = self.capture.desktop_rect() {
                    *self.desktop_update.lock().unwrap() = Some(d);
                }
            }
            Ok(false) => {}
            Err(e) => {
                log::warn!("display re-enumeration failed: {e:#}");
                return 0;
            }
        }
        self.layout_rev
    }

    fn run(mut self, rx: mpsc::Receiver<CaptureCmd>) {
        let mut probe = None;
        loop {
            let now = Instant::now();
            if probe.is_some_and(|due| due <= now) {
                probe = None;
                if self.capture.calibration_pending() {
                    let _ = self.capture.cursor();
                }
            }
            if probe.is_none() && self.capture.calibration_pending() {
                probe = Some(now + Duration::from_millis(50));
            }
            let next_record = self.recorder.as_ref().filter(|r| r.is_running()).map(Recorder::next_tick);
            // An always-readable request queue must not starve the recorder.
            if next_record.is_some_and(|due| due <= now) {
                self.tick();
            }
            let timeout = next_record.into_iter().chain(probe).min()
                .map(|due| due.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::from_secs(3600));
            match rx.recv_timeout(timeout) {
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    if let Some(mut r) = self.recorder.take() {
                        let _ = r.stop();
                    }
                    return;
                }
            }
        }
    }

    fn tick(&mut self) {
        let Some(rec) = self.recorder.as_mut() else { return };
        if !rec.is_running() {
            return;
        }
        if rec.over_time() {
            log::info!("recorder: max_seconds reached, stopping");
            self.finish_recording();
            return;
        }
        let factor = rec.factor();
        let want_cursor = rec.wants_cursor();
        if rec.zero_copy() {
            let shot = self
                .capture
                .grab_scanout(want_cursor)
                .map_err(|e| log::debug!("recorder: grab failed, repeating frame: {e:#}"))
                .ok();
            if let Err(e) = rec.push_scanout(shot.as_ref()) {
                log::warn!("recorder: {e:#}; stopping");
                self.finish_recording();
            }
            return;
        }
        let frame = match self.capture.grab(want_cursor, None) {
            Ok(shot) => {
                let mut img = recorder::downscale(&shot.rgba, factor);
                let (w, h) = (rec_dim(rec).0, rec_dim(rec).1);
                if img.dimensions() != (w, h) {
                    img = image::imageops::crop_imm(&img, 0, 0, w, h).to_image();
                }
                Some(img)
            }
            Err(e) => {
                log::debug!("recorder: grab failed, repeating frame: {e:#}");
                None
            }
        };
        if let Err(e) = rec.push(frame.as_ref()) {
            log::warn!("recorder: {e:#}; stopping");
            self.finish_recording();
        }
    }

    fn finish_recording(&mut self) {
        if let Some(mut r) = self.recorder.take() {
            let info = r.stop();
            if let Some(uid) = self.rec.owner_uid {
                chown_path(r.path(), uid);
            }
            log::info!(
                "recorder: stopped {} frames={} dropped={} finalized={:?} {}",
                info.path.as_deref().unwrap_or("?"),
                info.frames,
                info.dropped,
                info.finalized,
                info.error.as_deref().unwrap_or("")
            );
            self.last_info = Some(info);
        }
    }

    fn handle(&mut self, cmd: CaptureCmd) {
        match cmd {
            CaptureCmd::Motion => {}
            CaptureCmd::LayoutRev(reply) => {
                let _ = reply.send(self.hotplug());
            }
            CaptureCmd::Export(reply) => {
                let layout_rev = self.hotplug();
                if layout_rev == 0 {
                    let _ = reply.send(Err(anyhow!("cannot verify layout, stop any recording first")));
                    return;
                }
                let at = Instant::now();
                let frame = self.capture.export().map(|(frame, render_node, region)| stream::Export {
                    frame, render_node, region, at, layout_rev,
                });
                let _ = reply.send(frame);
            }
            CaptureCmd::Screenshot {
                cursor,
                region,
                max_side,
                format,
                quality,
                reply,
            } => {
                let layout_rev = self.hotplug();
                let r = self
                    .capture
                    .screenshot(cursor, region, max_side, format, quality)
                    .and_then(|(info, bytes)| {
                        let mut data = serde_json::to_value(info)?;
                        data["layout_rev"] = json!(layout_rev);
                        Ok((data, bytes))
                    });
                let _ = reply.send(r);
            }
            CaptureCmd::Cursor(reply) => {
                self.hotplug();
                let _ = reply.send(self.capture.cursor().and_then(|c| Ok(serde_json::to_value(c)?)));
            }
            CaptureCmd::Displays(reply) => {
                let layout_rev = self.hotplug();
                let result = self.capture.displays().and_then(|d| Ok((serde_json::to_value(d)?, layout_rev)));
                let _ = reply.send(result);
            }
            CaptureCmd::Info(reply) => {
                let record_codec = match *self.rec.codec.lock().unwrap() {
                    _ if self.rec.zero_copy => Some(recorder::ZERO_COPY.to_string()),
                    None => Some("detecting".to_string()),
                    Some(c) => c.map(|c| c.name().to_string()),
                };
                let _ = reply.send(CaptureInfo {
                    gpu_driver: self.capture.gpu_driver(),
                    cursor_supported: self.capture.cursor_supported(),
                    record_codec,
                    layout: self.capture.layout(),
                });
            }
            CaptureCmd::SetLayout { monitors, reply } => {
                if self.recorder.as_ref().map(|r| r.is_running()).unwrap_or(false) {
                    let _ = reply.send(Err(anyhow!("cannot change the layout while recording")));
                } else {
                    self.hotplug();
                    let result = self.capture.set_layout(monitors);
                    if result.is_ok() {
                        self.layout_rev += 1;
                        self.desktop_update.lock().unwrap().take();
                    }
                    let _ = reply.send(result);
                }
            }
            CaptureCmd::RecordStart {
                name,
                fps,
                max_side,
                bitrate_kbps,
                max_seconds,
                cursor,
                reply,
            } => {
                let _ = reply.send(self.start_recording(name, fps, max_side, bitrate_kbps, max_seconds, cursor));
            }
            CaptureCmd::RecordStop(reply) => {
                if self.recorder.is_some() {
                    self.finish_recording();
                    let _ = reply.send(self.last_info.clone().ok_or_else(|| anyhow!("no recording")));
                } else {
                    let _ = reply.send(Err(anyhow!("not recording")));
                }
            }
            CaptureCmd::RecordStatus(reply) => {
                let info = match &self.recorder {
                    Some(r) => r.info(),
                    None => self.last_info.clone().unwrap_or(RecordInfo {
                        recording: false,
                        path: None,
                        codec: match self.rec.zero_copy {
                            true => Some(recorder::ZERO_COPY.to_string()),
                            false => self.codec().map(|c| c.name().to_string()),
                        },
                        width: 0,
                        height: 0,
                        fps: 0,
                        frames: 0,
                        dropped: 0,
                        seconds: 0.0,
                        finalized: None,
                        error: None,
                    }),
                };
                let _ = reply.send(info);
            }
        }
    }

    fn start_recording(
        &mut self,
        name: Option<String>,
        fps: u32,
        max_side: u32,
        bitrate_kbps: u32,
        max_seconds: u32,
        cursor: bool,
    ) -> Result<RecordInfo> {
        if self.recorder.as_ref().map(|r| r.is_running()).unwrap_or(false) {
            bail!("already recording {}", self.recorder.as_ref().unwrap().path().display());
        }
        let desktop = self.capture.desktop_rect()?;
        let (factor, w, h) = recorder::plan_size(desktop.width, desktop.height, max_side);
        let base = match name {
            Some(n) if !n.is_empty() => sanitize(&n),
            _ => format!("rec-{}", unix_time()),
        };
        let path = self.rec.dir.join(format!("{base}.mp4"));
        let opts = RecordOpts {
            path,
            fps: fps.clamp(1, 60),
            factor,
            width: w,
            height: h,
            bitrate_kbps: bitrate_kbps.clamp(200, 80_000),
            max_seconds: max_seconds.clamp(1, 6 * 3600),
            cursor,
        };
        let rec = match self.rec.zero_copy {
            true => match Recorder::start_zero_copy(opts.clone()) {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("recorder: zero-copy start failed ({e:#}), trying GStreamer");
                    Recorder::start(self.gst_codec()?, opts)?
                }
            },
            false => Recorder::start(self.gst_codec()?, opts)?,
        };
        let info = rec.info();
        self.recorder = Some(rec);
        self.last_info = None;
        // First frame right away.
        self.tick();
        Ok(info)
    }
}

impl CaptureWorker {
    fn codec(&self) -> Option<Codec> {
        self.rec.codec.lock().unwrap().flatten()
    }

    fn gst_codec(&self) -> Result<Codec> {
        match *self.rec.codec.lock().unwrap() {
            None => bail!("encoder detection still running, retry in a few seconds"),
            Some(None) => bail!("recording disabled: no usable GStreamer H.264 encoder"),
            Some(Some(c)) => Ok(c),
        }
    }
}

fn rec_dim(r: &Recorder) -> (u32, u32) {
    let i = r.info();
    (i.width, i.height)
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .take(80)
        .collect()
}

fn unix_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn chown_path(path: &Path, uid: u32) {
    if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
        unsafe {
            libc::chown(c.as_ptr(), uid, u32::MAX);
        }
    }
}

pub struct Daemon {
    activity: activity::Watch,
    stream_uid: Option<u32>,
    stream_worker: Option<std::thread::JoinHandle<()>>,
    capture_tx: Sender<CaptureCmd>,
    pub input: Input,
    desktop_update: DesktopUpdate,
    record_dir: String,
    layout_file: PathBuf,
    started: Instant,
    served: u64,
}

/// The saved layout, None when there is none.
pub fn load_layout(path: &Path) -> Result<Option<Vec<LayoutMonitor>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).context("decode saved layout")?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("read saved layout"),
    }
}

/// Keep the pushed layout for the next start; an empty layout removes it.
fn save_layout(path: &Path, monitors: &[LayoutMonitor]) -> Result<()> {
    if monitors.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).context("remove saved layout"),
        }
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(monitors)?).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))
}

impl Daemon {
    pub fn new(
        mut capture: Capturer,
        input: Input,
        rec: RecordConfig,
        layout_file: PathBuf,
        stream_uid: Option<u32>,
        seat: Option<&str>,
    ) -> Self {
        capture.track_motion(input.motion());
        let record_dir = rec.dir.display().to_string();
        if let Err(e) = fs::create_dir_all(&rec.dir) {
            log::warn!("create {}: {e}", rec.dir.display());
        } else if let Some(uid) = rec.owner_uid {
            let _ = fs::set_permissions(&rec.dir, fs::Permissions::from_mode(0o755));
            chown_path(&rec.dir, uid);
        }
        let (tx, rx) = mpsc::channel();
        let desktop_update: DesktopUpdate = Default::default();
        let worker = CaptureWorker {
            // Avoid reusing the same generation after a daemon restart.
            layout_rev: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_nanos() as u64,
            capture,
            rec,
            recorder: None,
            last_info: None,
            desktop_update: desktop_update.clone(),
        };
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || worker.run(rx))
            .expect("spawn capture thread");
        Self {
            activity: activity::Watch::new(seat),
            stream_uid,
            stream_worker: None,
            capture_tx: tx,
            input,
            desktop_update,
            record_dir,
            layout_file,
            started: Instant::now(),
            served: 0,
        }
    }

    /// Apply a desktop rect the capture thread found after a hotplug.
    fn sync_pointer(&mut self) -> Result<()> {
        let pending = self.desktop_update.lock().unwrap().take();
        match pending {
            Some(d) => self.input.set_desktop(d).inspect_err(|_| {
                self.desktop_update.lock().unwrap().get_or_insert(d);
            }),
            None => Ok(()),
        }
    }

    fn ask<T>(&self, make: impl FnOnce(Sender<T>) -> CaptureCmd) -> Result<T> {
        let (tx, rx) = mpsc::channel();
        self.capture_tx
            .send(make(tx))
            .map_err(|_| anyhow!("capture thread gone"))?;
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow!("capture thread did not answer in 30 s"))
    }

    /// One screenshot, used by `--check`.
    pub fn screenshot(&self, max_side: Option<u32>) -> Result<(serde_json::Value, Vec<u8>)> {
        self.ask(|reply| CaptureCmd::Screenshot {
            cursor: true,
            region: None,
            max_side,
            format: ImageFormat::Png,
            quality: None,
            reply,
        })?
    }

    pub fn serve(&mut self, socket: &Path, group: Option<&str>, owner: Option<&str>) -> Result<()> {
        if let Some(dir) = socket.parent() {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let _ = fs::remove_file(socket);
        let listener = UnixListener::bind(socket)
            .with_context(|| format!("bind {}", socket.display()))?;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o660))?;
        chown_socket(socket, owner, group)?;
        log::info!("listening on {}", socket.display());
        for conn in listener.incoming() {
            match conn {
                Ok(stream) => {
                    if let Err(e) = self.handle(stream) {
                        log::warn!("connection error: {e:#}");
                    }
                }
                Err(e) => log::warn!("accept: {e}"),
            }
        }
        Ok(())
    }

    fn handle(&mut self, mut stream: UnixStream) -> Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let raw = read_json_frame(&mut stream)?;
        let req: Request = match serde_json::from_slice(&raw) {
            Ok(r) => r,
            Err(e) => {
                return reply_err(&mut stream, format!("bad request: {e}"));
            }
        };
        self.served += 1;
        if let Request::Stream { fps } = req {
            return self.start_stream(stream, fps);
        }
        if let Request::ActivityWatch = req {
            return self.activity.start(stream);
        }
        // Complete a pending pointer resize before the final revision check.
        // Do not resize into a different layout between validation and dispatch.
        if let Err(e) = self.sync_pointer() {
            return reply_err(&mut stream, e.to_string());
        }
        let req = match req {
            Request::Guarded { layout_rev, action } => {
                if self.input.has_held_controls() {
                    return reply_err(&mut stream, "virtual keys or buttons already held".into());
                }
                let current = self.ask(CaptureCmd::LayoutRev)?;
                if let Err(e) = validate_gesture(layout_rev, current, &action) {
                    return reply_err(&mut stream, e.to_string());
                }
                *action
            }
            req => req,
        };
        let t0 = Instant::now();
        let name = op_name(&req);
        let motion = matches!(req, Request::Click { .. } | Request::Drag { .. }
            | Request::PenClick { .. } | Request::PenStroke { .. }
            | Request::Scroll { .. } | Request::PointerMove { .. } | Request::Wake);
        if motion || matches!(req, Request::Type { .. } | Request::KeyCombo { .. } | Request::KeyHold { .. }) {
            self.input.watch(Some(stream.try_clone()?));
        }
        let result = self.dispatch(req);
        self.input.watch(None);
        if motion {
            let _ = self.capture_tx.send(CaptureCmd::Motion);
        }
        let ms = t0.elapsed().as_secs_f32() * 1000.0;
        match result {
            Ok((data, payload)) => {
                log::debug!("{name}: ok in {ms:.1} ms, {} payload bytes", payload.len());
                let header = Header {
                    ok: true,
                    error: None,
                    data,
                    bytes: payload.len() as u64,
                };
                write_frame(&mut stream, &serde_json::to_vec(&header)?, &payload)
            }
            Err(e) => {
                log::warn!("{name}: {e:#} ({ms:.1} ms)");
                reply_err(&mut stream, format!("{e:#}"))
            }
        }
    }

    fn dispatch(&mut self, req: Request) -> Result<(serde_json::Value, Vec<u8>)> {
        use Request::*;
        let empty = Vec::new();
        Ok(match req {
            Guarded { .. } => bail!("nested guarded request"),
            Stream { .. } => bail!("stream requires a dedicated connection"),
            ActivityWatch => bail!("activity watch requires a dedicated connection"),
            Ping => (json!({"pong": true}), empty),
            SetLayout { monitors } => {
                let saved = monitors.clone();
                let desktop = self.ask(|reply| CaptureCmd::SetLayout { monitors, reply })??;
                *self.desktop_update.lock().unwrap() = Some(desktop);
                self.sync_pointer()?;
                if let Err(e) = save_layout(&self.layout_file, &saved) {
                    log::warn!("layout applied but not saved: {e:#}");
                }
                (serde_json::to_value(self.status()?)?, empty)
            }
            Status => (serde_json::to_value(self.status()?)?, empty),
            Displays => (self.ask(CaptureCmd::Displays)??.0, empty),
            Screenshot {
                max_side,
                format,
                quality,
                cursor,
                region,
            } => self.ask(|reply| CaptureCmd::Screenshot {
                cursor: cursor.unwrap_or(true),
                region,
                max_side,
                format,
                quality,
                reply,
            })??,
            Cursor => (self.ask(CaptureCmd::Cursor)??, empty),
            PointerMove { x, y } => {
                self.input.move_to(x, y)?;
                (json!({}), empty)
            }
            PointerButton { button, down } => {
                self.input.button(button, down)?;
                (json!({}), empty)
            }
            Click {
                x,
                y,
                button,
                count,
                modifiers,
            } => {
                self.input
                    .with_modifiers(&modifiers, |i| i.click(x, y, button, count))?;
                (json!({}), empty)
            }
            Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                steps,
                modifiers,
            } => {
                self.input.with_modifiers(&modifiers, |i| {
                    i.drag((from_x, from_y), (to_x, to_y), button, steps)
                })?;
                (json!({}), empty)
            }
            PenClick { x, y, pressure, tilt_x, tilt_y, eraser, modifiers } => {
                let point = PenPoint { x, y, pressure, tilt_x, tilt_y };
                self.input.pen_gesture(&[point], eraser, false, None, &modifiers)?;
                (json!({}), empty)
            }
            PenStroke { points, eraser, smooth, duration, modifiers } => {
                self.input.pen_gesture(&points, eraser, smooth, duration, &modifiers)?;
                (json!({}), empty)
            }
            Scroll {
                x,
                y,
                dx,
                dy,
                modifiers,
            } => {
                self.input
                    .with_modifiers(&modifiers, |i| i.scroll(x, y, dx, dy))?;
                (json!({}), empty)
            }
            KeyHold { keys, seconds } => {
                self.input.hold(&keys, seconds)?;
                (json!({}), empty)
            }
            Key { code, down } => {
                self.input.key(code, down)?;
                (json!({}), empty)
            }
            KeyCombo { keys } => {
                self.input.combo(&keys)?;
                (json!({}), empty)
            }
            Type { text, delay_ms } => {
                self.input.type_text(&text, delay_ms.unwrap_or(12))?;
                (json!({"typed": text.chars().count()}), empty)
            }
            Wake => {
                self.input.wake()?;
                (json!({}), empty)
            }
            RecordStart {
                name,
                fps,
                max_side,
                bitrate_kbps,
                max_seconds,
                cursor,
            } => {
                let info = self.ask(|reply| CaptureCmd::RecordStart {
                    name,
                    fps: fps.unwrap_or(15),
                    max_side: max_side.unwrap_or(1920),
                    bitrate_kbps: bitrate_kbps.unwrap_or(6000),
                    max_seconds: max_seconds.unwrap_or(600),
                    cursor: cursor.unwrap_or(true),
                    reply,
                })??;
                (serde_json::to_value(info)?, empty)
            }
            RecordStop => {
                let info = self.ask(CaptureCmd::RecordStop)??;
                (serde_json::to_value(info)?, empty)
            }
            RecordStatus => {
                let info = self.ask(CaptureCmd::RecordStatus)?;
                (serde_json::to_value(info)?, empty)
            }
        })
    }

    fn status(&mut self) -> Result<Status> {
        let (displays, layout_rev) = self.ask(CaptureCmd::Displays)??;
        // Displays may just have re-enumerated; let the pointer follow first
        // so `desktop` below is what input will use.
        self.sync_pointer()?;
        let info = self.ask(CaptureCmd::Info)?;
        let (pointer_device, keyboard_device, pen_device) = self.input.names();
        Ok(Status {
            layout_rev,
            version: env!("CARGO_PKG_VERSION").to_string(),
            build_id: env!("KMSCUA_BUILD_ID").to_string(),
            build: env!("KMSCUA_BUILD").to_string(),
            uptime_s: self.started.elapsed().as_secs(),
            gpu_driver: info.gpu_driver,
            displays: serde_json::from_value(displays)?,
            desktop: self.input.desktop(),
            layout: info.layout,
            pointer_device,
            keyboard_device,
            pen_device,
            cursor_supported: info.cursor_supported,
            requests_served: self.served,
            record_dir: info.record_codec.as_ref().map(|_| self.record_dir.clone()),
            record_codec: info.record_codec,
        })
    }
}

fn validate_gesture(expected: u64, current: u64, req: &Request) -> Result<()> {
    if current == 0 || expected != current {
        bail!("display layout changed since observation, take another screenshot");
    }
    if !matches!(req, Request::PointerMove { .. } | Request::Click { .. } | Request::Drag { .. }
        | Request::PenClick { .. } | Request::PenStroke { .. }
        | Request::Scroll { .. } | Request::KeyCombo { .. } | Request::Type { .. }) {
        bail!("expected one complete input gesture");
    }
    Ok(())
}

#[test]
fn stale_or_incomplete_gestures_never_reach_input() {
    let click = Request::PointerMove { x: 10, y: 20 };
    assert!(validate_gesture(4, 4, &click).is_ok());
    assert!(validate_gesture(0, 0, &click).is_err());
    assert!(validate_gesture(4, 5, &click).is_err());
    assert!(validate_gesture(4, 4, &Request::Key { code: 2, down: true }).is_err());
    assert!(validate_gesture(4, 4, &Request::Guarded { layout_rev: 4, action: Box::new(click) }).is_err());
}

fn reply_err(stream: &mut UnixStream, message: String) -> Result<()> {
    let header = Header {
        ok: false,
        error: Some(message),
        data: serde_json::Value::Null,
        bytes: 0,
    };
    write_frame(stream, &serde_json::to_vec(&header)?, &[])?;
    stream.flush()?;
    Ok(())
}

fn op_name(req: &Request) -> &'static str {
    use Request::*;
    match req {
        Guarded { .. } => "guarded",
        Stream { .. } => "stream",
        ActivityWatch => "activity_watch",
        Ping => "ping",
        Status => "status",
        Displays => "displays",
        Screenshot { .. } => "screenshot",
        Cursor => "cursor",
        PointerMove { .. } => "pointer_move",
        PointerButton { .. } => "pointer_button",
        Click { .. } => "click",
        Drag { .. } => "drag",
        PenClick { .. } => "pen_click",
        PenStroke { .. } => "pen_stroke",
        Scroll { .. } => "scroll",
        Key { .. } => "key",
        KeyCombo { .. } => "key_combo",
        KeyHold { .. } => "key_hold",
        Type { .. } => "type",
        Wake => "wake",
        RecordStart { .. } => "record_start",
        RecordStop => "record_stop",
        RecordStatus => "record_status",
        SetLayout { .. } => "set_layout",
    }
}

pub fn lookup_uid(user: &str) -> Result<u32> {
    let cname = std::ffi::CString::new(user)?;
    let pw = unsafe { libc::getpwnam(cname.as_ptr()) };
    if pw.is_null() {
        bail!("user {user} does not exist");
    }
    Ok(unsafe { (*pw).pw_uid })
}

fn chown_socket(path: &Path, owner: Option<&str>, group: Option<&str>) -> Result<()> {
    let mut uid = u32::MAX;
    let mut gid = u32::MAX;
    if let Some(u) = owner {
        uid = lookup_uid(u)?;
    }
    if let Some(g) = group {
        let cname = std::ffi::CString::new(g)?;
        let gr = unsafe { libc::getgrnam(cname.as_ptr()) };
        if gr.is_null() {
            bail!("group {g} does not exist (groupadd {g})");
        }
        gid = unsafe { (*gr).gr_gid };
    }
    if uid == u32::MAX && gid == u32::MAX {
        return Ok(());
    }
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    let rc = unsafe { libc::chown(cpath.as_ptr(), uid, gid) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("chown socket");
    }
    Ok(())
}
