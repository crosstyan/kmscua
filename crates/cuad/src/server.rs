mod activity;
mod stream;

use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use kmscua::{
    read_json_frame, write_frame, Header, ImageFormat, LayoutMonitor, PenPoint, Rect, Request, Status,
};
use serde_json::json;

use crate::capture::Capturer;
use crate::input::Input;
enum CaptureCmd {
    Export(Sender<Result<stream::Export>>),
    LayoutRev(Sender<u64>),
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
    SetLayout {
        monitors: Vec<LayoutMonitor>,
        reply: Sender<Result<Rect>>,
    },
}

struct CaptureInfo {
    gpu_driver: Option<String>,
    cursor_supported: bool,
    layout: Option<String>,
}

type DesktopUpdate = Arc<Mutex<Option<Rect>>>;

struct CaptureWorker {
    layout_rev: u64,
    capture: Capturer,
    desktop_update: DesktopUpdate,
}

impl CaptureWorker {
    fn hotplug(&mut self) -> u64 {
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
            let timeout = probe
                .map(|due| due.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::from_secs(3600));
            match rx.recv_timeout(timeout) {
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            }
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
                    let _ = reply.send(Err(anyhow!("cannot verify layout")));
                    return;
                }
                let at = Instant::now();
                let frame = self.capture.export().map(|(frame, render_node, region)| stream::Export {
                    frame,
                    render_node,
                    region,
                    at,
                    layout_rev,
                });
                let _ = reply.send(frame);
            }
            CaptureCmd::Screenshot { cursor, region, max_side, format, quality, reply } => {
                let layout_rev = self.hotplug();
                let r = self.capture.screenshot(cursor, region, max_side, format, quality).and_then(
                    |(mut info, bytes)| {
                        info.layout_rev = layout_rev;
                        let data = serde_json::to_value(info)?;
                        Ok((data, bytes))
                    },
                );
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
                let _ = reply.send(CaptureInfo {
                    gpu_driver: self.capture.gpu_driver(),
                    cursor_supported: self.capture.cursor_supported(),
                    layout: self.capture.layout(),
                });
            }
            CaptureCmd::SetLayout { monitors, reply } => {
                self.hotplug();
                let result = self.capture.set_layout(monitors);
                if result.is_ok() {
                    self.layout_rev += 1;
                    self.desktop_update.lock().unwrap().take();
                }
                let _ = reply.send(result);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerPolicy {
    pub control_uid: Option<u32>,
    pub stream_uid: Option<u32>,
    pub stream_only_uid: Option<u32>,
}

impl PeerPolicy {
    pub fn validate(&self) -> Result<()> {
        if let (Some(full), Some(only)) = (self.stream_uid, self.stream_only_uid) {
            if full == only {
                bail!("--stream-user and --stream-only-user cannot resolve to the same UID ({only})");
            }
        }
        Ok(())
    }

    pub fn allows_stream(&self, peer_uid: u32) -> bool {
        self.stream_uid == Some(peer_uid) || self.stream_only_uid == Some(peer_uid)
    }

    pub fn is_stream_only(&self, peer_uid: u32) -> bool {
        self.stream_only_uid == Some(peer_uid) && self.control_uid != Some(peer_uid)
    }

    pub fn check(&self, peer_uid: u32, req: &Request) -> Result<()> {
        if self.is_stream_only(peer_uid) {
            match req {
                Request::Ping
                | Request::Status
                | Request::Displays
                | Request::Cursor
                | Request::Stream { .. } => {}
                _ => bail!("peer uid {peer_uid} is restricted to read/stream operations"),
            }
        }
        if matches!(req, Request::Stream { .. }) && !self.allows_stream(peer_uid) {
            bail!("raw scanout export requires cuad --stream-user or --stream-only-user USER");
        }
        Ok(())
    }

    fn admit(&self, stream: &mut UnixStream) -> Result<Option<Request>> {
        let raw = read_json_frame(stream)?;
        let req: Request = match serde_json::from_slice(&raw) {
            Ok(r) => r,
            Err(e) => {
                reply_err(stream, format!("bad request: {e}"))?;
                return Ok(None);
            }
        };
        let peer_uid =
            rustix::net::sockopt::socket_peercred(&*stream).context("read peer credentials")?.uid.as_raw();
        if let Err(e) = self.check(peer_uid, &req) {
            reply_err(stream, format!("{e:#}"))?;
            return Ok(None);
        }
        Ok(Some(req))
    }
}

pub struct Daemon {
    activity: activity::Watch,
    streams: stream::Streams,
    peer_policy: PeerPolicy,
    seat: String,
    capture_tx: Sender<CaptureCmd>,
    pub input: Input,
    desktop_update: DesktopUpdate,
    layout_file: PathBuf,
    started: Instant,
    served: u64,
}

pub fn load_layout(path: &Path) -> Result<Option<Vec<LayoutMonitor>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).context("decode saved layout")?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("read saved layout"),
    }
}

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
    fs::write(&tmp, serde_json::to_vec_pretty(monitors)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))
}

impl Daemon {
    pub fn new(
        mut capture: Capturer,
        input: Input,
        layout_file: PathBuf,
        peer_policy: PeerPolicy,
        seat: Option<&str>,
    ) -> Self {
        capture.track_motion(input.motion());
        let (tx, rx) = mpsc::channel();
        let desktop_update: DesktopUpdate = Default::default();
        let worker = CaptureWorker {
            layout_rev: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64,
            capture,
            desktop_update: desktop_update.clone(),
        };
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || worker.run(rx))
            .expect("spawn capture thread");
        Self {
            activity: activity::Watch::new(seat),
            streams: stream::Streams::new(peer_policy),
            peer_policy,
            seat: seat.unwrap_or("seat0").to_string(),
            capture_tx: tx,
            input,
            desktop_update,
            layout_file,
            started: Instant::now(),
            served: 0,
        }
    }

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
        self.capture_tx.send(make(tx)).map_err(|_| anyhow!("capture thread gone"))?;
        rx.recv_timeout(Duration::from_secs(30)).map_err(|_| anyhow!("capture thread did not answer in 30 s"))
    }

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
        let listener = kmscua::Listener::bind(socket, 0o660)
            .with_context(|| format!("listen on {}", socket.display()))?;
        chown_socket(socket, owner, group)?;
        log::info!("listening on {}", socket.display());
        for conn in listener.socket.incoming() {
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

    fn handle(&mut self, stream: UnixStream) -> Result<()> {
        let policy = self.peer_policy;
        handle_connection_gated(&policy, stream, |s, req| self.handle_admitted(s, req))
    }

    fn handle_admitted(&mut self, mut stream: UnixStream, req: Request) -> Result<()> {
        self.served += 1;
        if let Request::Stream { fps } = req {
            return self.streams.start(stream, fps, &self.capture_tx, self.started);
        }
        if let Request::ActivityWatch = req {
            return self.activity.start(stream);
        }
        if let Err(e) = self.sync_pointer() {
            return reply_err(&mut stream, e.to_string());
        }
        let req = match req {
            Request::Guarded { layout_rev, action } => {
                let idle_check = if matches!(action.as_ref(), Request::PointerMove { .. }) {
                    self.input.is_move_idle()
                } else {
                    self.input.is_idle()
                };
                if let Err(e) = idle_check {
                    return reply_err(&mut stream, e.to_string());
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
        let motion = matches!(
            req,
            Request::Click { .. }
                | Request::Drag { .. }
                | Request::PenClick { .. }
                | Request::PenStroke { .. }
                | Request::Scroll { .. }
                | Request::PointerMove { .. }
                | Request::Wake
        );
        if motion || matches!(req, Request::Type { .. } | Request::KeyCombo { .. } | Request::KeyHold { .. })
        {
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
                let header = Header { ok: true, error: None, data, bytes: payload.len() as u64 };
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
            InputIdle => {
                self.input.is_idle()?;
                (json!({"idle": true}), empty)
            }
            ReleaseAll => {
                self.input.release_all();
                self.input.is_idle()?;
                (json!({"idle": true}), empty)
            }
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
            Screenshot { max_side, format, quality, cursor, region } => {
                self.ask(|reply| CaptureCmd::Screenshot {
                    cursor: cursor.unwrap_or(true),
                    region,
                    max_side,
                    format,
                    quality,
                    reply,
                })??
            }
            Cursor => (self.ask(CaptureCmd::Cursor)??, empty),
            PointerMove { x, y } => {
                self.input.move_to(x, y)?;
                (json!({}), empty)
            }
            PointerButton { button, down } => {
                self.input.button(button, down)?;
                (json!({}), empty)
            }
            Click { x, y, button, count, modifiers } => {
                self.input.with_modifiers(&modifiers, |i| i.click(x, y, button, count))?;
                (json!({}), empty)
            }
            Drag { from_x, from_y, to_x, to_y, button, steps, modifiers } => {
                self.input
                    .with_modifiers(&modifiers, |i| i.drag((from_x, from_y), (to_x, to_y), button, steps))?;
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
            Scroll { x, y, dx, dy, modifiers } => {
                self.input.with_modifiers(&modifiers, |i| i.scroll(x, y, dx, dy))?;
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
        })
    }

    fn status(&mut self) -> Result<Status> {
        let (displays, layout_rev) = self.ask(CaptureCmd::Displays)??;
        self.sync_pointer()?;
        let info = self.ask(CaptureCmd::Info)?;
        let (pointer_device, keyboard_device, pen_device) = self.input.names();
        Ok(Status {
            layout_rev,
            seat: Some(self.seat.clone()),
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
        })
    }
}

fn validate_gesture(expected: u64, current: u64, req: &Request) -> Result<()> {
    if current == 0 || expected != current {
        bail!("display layout changed since observation, take another screenshot");
    }
    if !matches!(
        req,
        Request::PointerMove { .. }
            | Request::Click { .. }
            | Request::Drag { .. }
            | Request::PenClick { .. }
            | Request::PenStroke { .. }
            | Request::Scroll { .. }
            | Request::KeyCombo { .. }
            | Request::KeyHold { .. }
            | Request::Type { .. }
    ) {
        bail!("expected one complete input gesture");
    }
    Ok(())
}

#[test]
fn stale_or_incomplete_gestures_never_reach_input() {
    let click = Request::PointerMove { x: 10, y: 20 };
    assert!(validate_gesture(4, 4, &click).is_ok());
    assert!(validate_gesture(4, 4, &Request::KeyHold { keys: vec!["a".into()], seconds: 1.0 }).is_ok());
    assert!(validate_gesture(0, 0, &click).is_err());
    assert!(validate_gesture(4, 5, &click).is_err());
    assert!(validate_gesture(4, 4, &Request::Key { code: 2, down: true }).is_err());
    assert!(
        validate_gesture(4, 4, &Request::PointerButton { button: kmscua::Button::Left, down: true }).is_err()
    );
    assert!(validate_gesture(4, 4, &Request::InputIdle).is_err());
    assert!(validate_gesture(4, 4, &Request::ReleaseAll).is_err());
    assert!(validate_gesture(4, 4, &Request::Guarded { layout_rev: 4, action: Box::new(click) }).is_err());
}

#[test]
fn stream_only_peer_acl_allows_read_and_stream_but_rejects_control() {
    let policy = PeerPolicy { control_uid: Some(1000), stream_uid: None, stream_only_uid: Some(2000) };
    assert!(policy.validate().is_ok());
    // Stream-only peer (2000) can read and stream.
    for req in
        [Request::Ping, Request::Status, Request::Displays, Request::Cursor, Request::Stream { fps: 30 }]
    {
        assert!(policy.check(2000, &req).is_ok(), "stream-only should allow {req:?}");
    }
    // Stream-only peer (2000) cannot send input, layout, screenshot, activity watch, or barriers.
    for req in [
        Request::PointerMove { x: 1, y: 2 },
        Request::Click { x: 1, y: 2, button: kmscua::Button::Left, count: 1, modifiers: vec![] },
        Request::KeyCombo { keys: vec!["a".into()] },
        Request::Type { text: "hi".into(), delay_ms: None },
        Request::SetLayout { monitors: vec![] },
        Request::Wake,
        Request::ActivityWatch,
        Request::InputIdle,
        Request::ReleaseAll,
        Request::Screenshot {
            max_side: None,
            format: ImageFormat::Png,
            quality: None,
            cursor: None,
            region: None,
        },
        Request::Guarded { layout_rev: 1, action: Box::new(Request::PointerMove { x: 1, y: 2 }) },
    ] {
        assert!(policy.check(2000, &req).is_err(), "stream-only must reject {req:?}");
    }
    // Control user (1000) can send control ops but not Stream without --stream-user.
    assert!(policy.check(1000, &Request::PointerMove { x: 1, y: 2 }).is_ok());
    assert!(policy.check(1000, &Request::InputIdle).is_ok());
    assert!(policy.check(1000, &Request::Stream { fps: 30 }).is_err());

    // Existing --stream-user still grants both stream and control.
    let legacy = PeerPolicy { control_uid: Some(1000), stream_uid: Some(1000), stream_only_uid: None };
    assert!(legacy.validate().is_ok());
    assert!(legacy.check(1000, &Request::Stream { fps: 30 }).is_ok());
    assert!(legacy.check(1000, &Request::PointerMove { x: 1, y: 2 }).is_ok());

    // Overlapping --stream-user and --stream-only-user on the same UID is rejected by validate(),
    // and restricted role takes precedence for non-owners (including UID 0).
    for uid in [0u32, 2000u32] {
        let overlap =
            PeerPolicy { control_uid: Some(1000), stream_uid: Some(uid), stream_only_uid: Some(uid) };
        assert!(overlap.validate().is_err());
        assert!(overlap.check(uid, &Request::Stream { fps: 30 }).is_ok());
        assert!(overlap.check(uid, &Request::PointerMove { x: 1, y: 2 }).is_err());
    }

    // When stream_only_uid equals explicit control_uid, control user is not locked out.
    let same = PeerPolicy { control_uid: Some(1000), stream_uid: None, stream_only_uid: Some(1000) };
    assert!(same.validate().is_ok());
    assert!(same.check(1000, &Request::Stream { fps: 30 }).is_ok());
    assert!(same.check(1000, &Request::PointerMove { x: 1, y: 2 }).is_ok());

    // Drive denied and allowed requests through the real SO_PEERCRED socket admission
    // boundary with a dispatch counter verifying zero dispatch on denial.
    fn run_boundary(policy: PeerPolicy, req: &Request, dispatched: &mut usize) -> Header {
        let (mut client, server_sock) = UnixStream::pair().unwrap();
        let body = serde_json::to_vec(req).unwrap();
        write_frame(&mut client, &body, &[]).unwrap();
        handle_connection_gated(&policy, server_sock, |mut s, _admitted| {
            *dispatched += 1;
            let ok = Header { ok: true, error: None, data: json!({"pong": true}), bytes: 0 };
            write_frame(&mut s, &serde_json::to_vec(&ok).unwrap(), &[])
        })
        .unwrap();
        serde_json::from_slice(&read_json_frame(&mut client).unwrap()).unwrap()
    }

    let (probe, _) = UnixStream::pair().unwrap();
    let uid = rustix::net::sockopt::socket_peercred(&probe).unwrap().uid.as_raw();
    let distinct_owner =
        PeerPolicy { control_uid: Some(uid.wrapping_add(1)), stream_uid: None, stream_only_uid: Some(uid) };
    let mut dispatched = 0usize;
    for denied_req in [
        Request::ActivityWatch,
        Request::Screenshot {
            max_side: None,
            format: ImageFormat::Png,
            quality: None,
            cursor: None,
            region: None,
        },
        Request::PointerMove { x: 4, y: 8 },
    ] {
        let denied = run_boundary(distinct_owner, &denied_req, &mut dispatched);
        assert!(!denied.ok && denied.error.unwrap().contains("restricted to read/stream operations"));
    }
    assert_eq!(
        dispatched, 0,
        "denied non-stream/input requests from dedicated viewer UID must not reach dispatch"
    );

    let live = PeerPolicy { control_uid: None, stream_uid: None, stream_only_uid: Some(uid) };
    let denied = run_boundary(
        live,
        &Request::Click { x: 0, y: 0, button: kmscua::Button::Left, count: 1, modifiers: vec![] },
        &mut dispatched,
    );
    assert!(!denied.ok && denied.error.unwrap().contains("restricted"));
    assert_eq!(dispatched, 0, "denied click must not reach dispatch");

    let allowed = run_boundary(distinct_owner, &Request::Ping, &mut dispatched);
    assert!(allowed.ok);
    assert_eq!(dispatched, 1);

    // Same-UID exception through the real SO_PEERCRED boundary: when stream_only_uid == control_uid,
    // the configured control owner retains input access.
    let shared_owner = PeerPolicy { control_uid: Some(uid), stream_uid: None, stream_only_uid: Some(uid) };
    let owner_input = run_boundary(shared_owner, &Request::PointerMove { x: 4, y: 8 }, &mut dispatched);
    assert!(owner_input.ok);
    assert_eq!(dispatched, 2);
}

fn handle_connection_gated(
    policy: &PeerPolicy,
    mut stream: UnixStream,
    on_admitted: impl FnOnce(UnixStream, Request) -> Result<()>,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let Some(req) = policy.admit(&mut stream)? else {
        return Ok(());
    };
    on_admitted(stream, req)
}

fn reply_err(stream: &mut UnixStream, message: String) -> Result<()> {
    let header = Header { ok: false, error: Some(message), data: serde_json::Value::Null, bytes: 0 };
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
        InputIdle => "input_idle",
        ReleaseAll => "release_all",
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
