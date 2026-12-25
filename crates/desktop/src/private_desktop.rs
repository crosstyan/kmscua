use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::screencopy::{self, Frame};
use anyhow::{bail, ensure, Context, Result};
use kmscua::{
    sample_stroke, Button, CursorInfo, DisplayInfo, ImageFormat, PenPoint, Rect, Reply, Request, Status,
};
use kmscua_pixels::{finish, Shot};
use serde_json::json;

use crate::backend::Backend;
use crate::handedness::Handedness;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct PrivateDesktop {
    dir: PathBuf,
    inode: u64,
    region: Rect,
    tablet: bool,
    pointer: Mutex<(i32, i32)>,
    started: Instant,
    requests_served: AtomicU64,
}

impl PrivateDesktop {
    pub fn open(dir: &Path) -> Result<Self> {
        let metadata = dir
            .symlink_metadata()
            .with_context(|| format!("inspect private session dir {}", dir.display()))?;
        ensure!(
            metadata.is_dir()
                && metadata.mode() & 0o077 == 0
                && metadata.uid() == std::fs::metadata("/proc/self")?.uid(),
            "expected your own private session directory (mode 0700)"
        );
        let sock_path = dir.join("control.sock");
        let inode = sock_path
            .symlink_metadata()
            .with_context(|| format!("private control socket missing at {}", sock_path.display()))?
            .ino();
        let mut session = Self {
            dir: dir.to_owned(),
            inode,
            region: Rect { x: 0, y: 0, width: 0, height: 0 },
            tablet: false,
            pointer: Mutex::new((0, 0)),
            started: Instant::now(),
            requests_served: AtomicU64::new(0),
        };
        #[derive(serde::Deserialize)]
        struct Info {
            backend: String,
            width: u32,
            height: u32,
            #[serde(default)]
            tablet: bool,
        }
        let info: Info = serde_json::from_slice(&session.request(&["info"], 1024)?)?;
        ensure!(
            info.backend == "sway"
                && (160..=4096).contains(&info.width)
                && (120..=4096).contains(&info.height),
            "unsupported private output"
        );
        session.tablet = info.tablet;
        session.region.width = info.width;
        session.region.height = info.height;
        Ok(session)
    }

    pub fn region(&self) -> Rect {
        self.region
    }

    fn request(&self, args: &[&str], limit: u64) -> Result<Vec<u8>> {
        self.request_with_timeout(args, limit, DEFAULT_TIMEOUT)
    }

    fn request_with_timeout(&self, args: &[&str], limit: u64, timeout: Duration) -> Result<Vec<u8>> {
        let path = self.dir.join("control.sock");
        ensure!(path.symlink_metadata()?.ino() == self.inode, "private session replaced");
        let mut conn = UnixStream::connect(&path)
            .with_context(|| format!("connect to private desktop at {}", path.display()))?;
        conn.set_read_timeout(Some(timeout))?;
        conn.set_write_timeout(Some(timeout))?;
        conn.write_all(&serde_json::to_vec(args)?)?;
        conn.shutdown(Shutdown::Write)?;
        let mut status = [0u8; 1];
        conn.read_exact(&mut status)?;
        if status != *b"+" {
            let mut detail = Vec::new();
            let _ = conn.take(512).read_to_end(&mut detail);
            let msg = String::from_utf8_lossy(&detail).trim().to_owned();
            if msg.is_empty() {
                bail!("private desktop refused request");
            } else {
                bail!("private desktop refused request: {msg}");
            }
        }
        let mut response = Vec::new();
        conn.take(limit + 1).read_to_end(&mut response)?;
        ensure!(response.len() as u64 <= limit, "private response too large");
        Ok(response)
    }

    pub fn capture(&self, region: Option<Rect>, cursor: bool) -> Result<Frame> {
        let r = region.unwrap_or(self.region);
        ensure!(
            kmscua_pixels::clamp_rect(r, self.region.width, self.region.height) == Some(r),
            "screenshot region outside private desktop"
        );
        let path = self.request(&["screencopy"], 108)?;
        let path = Path::new(std::ffi::OsStr::from_bytes(&path));
        ensure!(path.is_absolute(), "expected a private Wayland socket");
        let socket = UnixStream::connect(path)?;
        screencopy::capture(socket, r, cursor, Instant::now() + DEFAULT_TIMEOUT)
    }

    pub fn focus_json(&self) -> Result<serde_json::Value> {
        let raw = self.request(&["focus"], 65536)?;
        serde_json::from_slice(&raw).context("decode private desktop focus JSON")
    }

    pub fn focused_window_id(&self) -> Result<Option<u64>> {
        let info = self.focus_json()?;
        Ok(info["id"].as_u64())
    }

    pub fn guarded_request(&self, window_id: u64, args: &[&str]) -> Result<()> {
        let id = window_id.to_string();
        let mut cmd = Vec::with_capacity(args.len() + 2);
        cmd.push("guard");
        cmd.push(id.as_str());
        cmd.extend_from_slice(args);
        self.send_ok(&cmd)
    }

    fn send_ok(&self, args: &[&str]) -> Result<()> {
        ensure!(self.request(args, 16)? == b"OK\n", "unexpected private input acknowledgement");
        Ok(())
    }

    fn pen(
        &self,
        points: &[PenPoint],
        smooth: bool,
        duration: Option<f32>,
        eraser: bool,
        modifiers: &[String],
    ) -> Result<Reply> {
        ensure!(self.tablet, "stylus input requires cuad or a private desktop started with --tablet");
        ensure!(modifiers.is_empty(), "private tablet does not support keyboard modifiers");
        let frames = sample_stroke(points, smooth, duration)?;
        let mut samples = Vec::with_capacity(frames.len());
        for (time, p) in frames {
            ensure!(
                (p.x as u32) < self.region.width && (p.y as u32) < self.region.height,
                "pen point ({}, {}) outside private desktop",
                p.x,
                p.y
            );
            samples.push((time.as_micros() as u64, p.x, p.y, p.pressure, p.tilt_x, p.tilt_y));
        }
        #[derive(serde::Serialize)]
        struct Stroke {
            eraser: bool,
            samples: Vec<(u64, i32, i32, f32, i32, i32)>,
        }
        let body = serde_json::to_string(&Stroke { eraser, samples })?;
        let reply = self.request_with_timeout(&["pen", &body], 16, Duration::from_secs(20))?;
        ensure!(reply == b"OK\n", "unexpected private tablet acknowledgement");
        let last = points.last().unwrap();
        *self.pointer.lock().unwrap() = (last.x, last.y);
        Ok(Reply::ok(json!({}), Vec::new()))
    }

    fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            name: "SWAY-1".into(),
            crtc_id: 1,
            connector_id: 1,
            x: 0,
            y: 0,
            width: self.region.width,
            height: self.region.height,
            refresh_hz: 60,
            active: true,
            primary: true,
            desktop: Some(self.region),
            scale: 1.0,
        }
    }

    fn status(&self) -> Status {
        Status {
            layout_rev: 1,
            seat: None,
            version: env!("CARGO_PKG_VERSION").into(),
            build_id: env!("KMSCUA_BUILD_ID").into(),
            build: env!("KMSCUA_BUILD").into(),
            uptime_s: self.started.elapsed().as_secs(),
            gpu_driver: Some("sway-headless".into()),
            displays: vec![self.display_info()],
            desktop: self.region,
            layout: Some("private".into()),
            pointer_device: "private-sway-pointer".into(),
            keyboard_device: "private-sway-keyboard".into(),
            pen_device: if self.tablet { "private-sway-tablet".into() } else { String::new() },
            cursor_supported: true,
            requests_served: self.requests_served.load(Ordering::Relaxed),
        }
    }

    fn button_name(b: Button) -> &'static str {
        match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        }
    }

    fn grab(&self, region: Option<Rect>, cursor: bool) -> Result<Shot<memmap2::MmapMut>> {
        let start = Instant::now();
        let Frame { mut pixels, bgra, region: r } = self.capture(region, cursor)?;
        for p in pixels.chunks_exact_mut(4) {
            if bgra {
                p.swap(0, 2);
            }
            p[3] = 255;
        }
        let rgba = image::ImageBuffer::from_raw(r.width, r.height, pixels).context("invalid SHM geometry")?;
        Ok(Shot { rgba, origin: (r.x, r.y), cursor: None, grab_ms: start.elapsed().as_secs_f32() * 1000.0 })
    }

    fn screenshot(
        &self,
        max_side: Option<u32>,
        format: ImageFormat,
        quality: Option<u8>,
        region: Option<Rect>,
        cursor: bool,
    ) -> Result<Reply> {
        ensure!(max_side != Some(0), "max_side must be > 0");
        let (mut info, payload) = finish(self.grab(region, cursor)?, max_side, format, quality)?;
        info.layout_rev = 1;
        let data = serde_json::to_value(info)?;
        Ok(Reply::ok(data, payload))
    }

    fn format_focus(info: &serde_json::Value) -> String {
        let id = info["id"].as_u64();
        let pid = info["pid"].as_u64();
        let app_id = info["app_id"].as_str();
        let title = info["title"].as_str();
        if id.is_none() && pid.is_none() && app_id.is_none() && title.is_none() {
            return "No focused window in private desktop\n".into();
        }
        let mut out = String::new();
        if let Some(app) = app_id {
            out.push_str(&format!("App: {app}\n"));
        }
        if let Some(t) = title {
            out.push_str(&format!("Window: \"{t}\"\n"));
        }
        let mut meta = Vec::new();
        if let Some(id) = id {
            meta.push(format!("id={id}"));
        }
        if let Some(pid) = pid {
            meta.push(format!("pid={pid}"));
        }
        if !meta.is_empty() {
            out.push_str(&format!("Metadata: {}\n", meta.join(", ")));
        }
        out
    }
}

impl Backend for PrivateDesktop {
    fn sample(&self, region: Option<Rect>) -> Result<image::RgbaImage> {
        kmscua_pixels::downscale_to(&self.grab(region, false)?.rgba, crate::backend::SAMPLE_SIZE)
    }

    fn call(&self, req: &Request) -> Result<Reply> {
        self.requests_served.fetch_add(1, Ordering::Relaxed);
        match req {
            Request::Ping => Ok(Reply::ok(json!({}), Vec::new())),
            Request::Status => Ok(Reply::ok(serde_json::to_value(self.status())?, Vec::new())),
            Request::Displays => Ok(Reply::ok(serde_json::to_value(vec![self.display_info()])?, Vec::new())),
            Request::Cursor => {
                let (x, y) = *self.pointer.lock().unwrap();
                let info = CursorInfo { visible: true, x, y, hot_x: 0, hot_y: 0, width: 0, height: 0 };
                Ok(Reply::ok(serde_json::to_value(info)?, Vec::new()))
            }
            Request::Screenshot { max_side, format, quality, region, cursor } => {
                self.screenshot(*max_side, *format, *quality, *region, cursor.unwrap_or(true))
            }
            Request::PointerMove { x, y } => {
                self.send_ok(&["move", &x.to_string(), &y.to_string()])?;
                *self.pointer.lock().unwrap() = (*x, *y);
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::Click { x, y, button, count, modifiers } => {
                ensure!(
                    modifiers.is_empty(),
                    "private desktop does not support modifier keys on pointer click"
                );
                self.send_ok(&[
                    "click",
                    &x.to_string(),
                    &y.to_string(),
                    Self::button_name(*button),
                    &count.to_string(),
                ])?;
                *self.pointer.lock().unwrap() = (*x, *y);
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::PenClick { x, y, pressure, tilt_x, tilt_y, eraser, modifiers } => {
                let point = PenPoint { x: *x, y: *y, pressure: *pressure, tilt_x: *tilt_x, tilt_y: *tilt_y };
                self.pen(&[point], false, None, *eraser, modifiers)
            }
            Request::PenStroke { points, eraser, smooth, duration, modifiers } => {
                self.pen(points, *smooth, *duration, *eraser, modifiers)
            }
            Request::Drag { from_x, from_y, to_x, to_y, button, modifiers, .. } => {
                ensure!(modifiers.is_empty(), "private desktop does not support modifier keys on drag");
                self.send_ok(&[
                    "drag",
                    &from_x.to_string(),
                    &from_y.to_string(),
                    &to_x.to_string(),
                    &to_y.to_string(),
                    Self::button_name(*button),
                ])?;
                *self.pointer.lock().unwrap() = (*to_x, *to_y);
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::Scroll { x, y, dx, dy, modifiers } => {
                ensure!(modifiers.is_empty(), "private desktop does not support modifier keys on scroll");
                self.send_ok(&["scroll", &x.to_string(), &y.to_string(), &dx.to_string(), &dy.to_string()])?;
                *self.pointer.lock().unwrap() = (*x, *y);
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::KeyCombo { keys } => {
                ensure!(!keys.is_empty(), "key combo cannot be empty");
                self.send_ok(&["key", &keys.join("+")])?;
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::Type { text, .. } => {
                self.send_ok(&["type", text])?;
                Ok(Reply::ok(json!({}), Vec::new()))
            }
            Request::InputIdle | Request::ReleaseAll => Ok(Reply::ok(json!({"idle": true}), Vec::new())),
            Request::Guarded { layout_rev, action } => {
                ensure!(
                    *layout_rev == 1,
                    "display layout changed since observation, take another screenshot"
                );
                ensure!(
                    matches!(
                        action.as_ref(),
                        Request::PointerMove { .. }
                            | Request::Click { .. }
                            | Request::Drag { .. }
                            | Request::PenClick { .. }
                            | Request::PenStroke { .. }
                            | Request::Scroll { .. }
                            | Request::KeyCombo { .. }
                            | Request::Type { .. }
                    ),
                    "expected one complete input gesture"
                );
                self.call(action)
            }
            Request::Wake => bail!("wake is not supported on a private desktop"),
            Request::SetLayout { .. } => bail!("layout is not supported on a private desktop"),
            Request::PointerButton { .. } | Request::Key { .. } | Request::KeyHold { .. } => {
                bail!("low-level press/release/hold is not supported on a private desktop")
            }
            Request::Stream { .. } | Request::ActivityWatch => {
                bail!("stream and activity watch are only supported on physical cuad")
            }
        }
    }

    fn supports_holds(&self) -> bool {
        false
    }

    fn requires_layout_guard(&self) -> bool {
        true
    }

    fn supports_pen(&self) -> bool {
        self.tablet
    }

    fn types_unicode(&self) -> bool {
        true
    }

    fn handedness(&self) -> Option<Handedness> {
        Some(Handedness::normal("private sway desktop"))
    }

    fn focused(&self) -> Option<Result<String>> {
        Some(self.focus_json().map(|v| Self::format_focus(&v)))
    }

    fn doctor(&self, buttons: Option<Handedness>) -> String {
        let status = self.status();
        let focus = self.focus_json().ok();
        let report = json!({
            "client_build": env!("KMSCUA_BUILD"),
            "private_dir": self.dir.display().to_string(),
            "daemon": status,
            "focus": focus,
            "can_screenshot": true,
            "can_input": true,
            "can_pen": self.tablet,
            "can_paste_unicode": true,
            "buttons": buttons,
            "notes": [],
        });
        serde_json::to_string_pretty(&report).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::thread;

    struct MockPrivate {
        dir: tempfile::TempDir,
        commands: mpsc::Receiver<Vec<String>>,
        handle: Option<thread::JoinHandle<Result<()>>>,
    }

    impl MockPrivate {
        fn start(tablet: bool) -> Result<Self> {
            let dir =
                tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir()?;
            let listener = UnixListener::bind(dir.path().join("control.sock"))?;
            let (tx, commands) = mpsc::channel();
            let handle = thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream?;
                    let mut body = Vec::new();
                    if stream.read_to_end(&mut body)? == 0 {
                        break;
                    }
                    let args: Vec<String> = serde_json::from_slice(&body)?;
                    let reply = match args[0].as_str() {
                        "info" => {
                            json!({"backend":"sway","width":320,"height":200,"tablet":tablet}).to_string()
                        }
                        "focus" => {
                            json!({"id":42,"pid":1234,"app_id":"demo.app","title":"Hello"}).to_string()
                        }
                        "move" | "click" | "drag" | "scroll" | "key" | "type" | "pen" => "OK\n".into(),
                        _ => bail!("unexpected command {args:?}"),
                    };
                    tx.send(args)?;
                    write!(stream, "+{reply}")?;
                }
                Ok(())
            });
            Ok(Self { dir, commands, handle: Some(handle) })
        }
    }

    impl Drop for MockPrivate {
        fn drop(&mut self) {
            drop(UnixStream::connect(self.dir.path().join("control.sock")));
            let result = self.handle.take().unwrap().join();
            if !thread::panicking() {
                result.unwrap().unwrap();
            }
        }
    }

    #[test]
    fn private_pen_sends_one_validated_timeline() -> Result<()> {
        let mock = MockPrivate::start(true)?;
        let desk = PrivateDesktop::open(mock.dir.path())?;
        assert!(desk.supports_pen());
        assert!(!desk.status().pen_device.is_empty());
        let p = PenPoint { x: 2, y: 3, pressure: 0.25, tilt_x: 1, tilt_y: -3 };
        let end = PenPoint { x: 80, y: 10, pressure: 1.0, ..p };
        assert!(desk.pen(&[p], false, None, false, &["shift".into()]).is_err());
        assert!(desk.pen(&[p, PenPoint { x: -1, ..end }], true, None, false, &[]).is_err());
        desk.call(&Request::PenStroke {
            points: vec![p, end],
            smooth: true,
            duration: Some(0.125),
            eraser: true,
            modifiers: vec![],
        })?;
        let commands = mock.commands.try_iter().collect::<Vec<_>>();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[1][0], "pen");
        let stroke: serde_json::Value = serde_json::from_str(&commands[1][1])?;
        assert_eq!(stroke["eraser"], true);
        let frames = stroke["samples"].as_array().unwrap();
        assert_eq!(frames.len(), 17);
        assert_eq!(frames[0], json!([0, 2, 3, 0.25, 1, -3]));
        assert_eq!(frames[16], json!([125000, 80, 10, 1.0, 1, -3]));
        Ok(())
    }

    #[test]
    fn backend_status_displays_cursor_input_screenshot_and_focus() -> Result<()> {
        let mock = MockPrivate::start(false)?;
        let desk = PrivateDesktop::open(mock.dir.path())?;
        assert!(desk.types_unicode());
        assert!(desk.handedness().is_some_and(|h| !h.swapped));

        let status: Status = desk.call(&Request::Status)?.data()?;
        assert_eq!(status.layout_rev, 1);
        assert!(status.pen_device.is_empty());
        let err = desk
            .call(&Request::PenStroke {
                points: vec![kmscua::PenPoint { x: 5, y: 7, pressure: 0.5, tilt_x: 0, tilt_y: 0 }],
                smooth: false,
                duration: None,
                eraser: true,
                modifiers: vec![],
            })
            .unwrap_err();
        assert!(err.to_string().contains("stylus input requires cuad"));
        assert_eq!(status.pointer_device, "private-sway-pointer");
        assert_eq!(status.keyboard_device, "private-sway-keyboard");
        assert_eq!(status.displays.len(), 1);
        assert_eq!(status.displays[0].name, "SWAY-1");
        assert_eq!(status.displays[0].desktop, Some(Rect { x: 0, y: 0, width: 320, height: 200 }));

        let displays: Vec<DisplayInfo> = desk.call(&Request::Displays)?.data()?;
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].name, "SWAY-1");

        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (0, 0));

        desk.call(&Request::PointerMove { x: 50, y: 30 })?;
        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (50, 30));

        desk.call(&Request::Click { x: 60, y: 40, button: Button::Right, count: 2, modifiers: vec![] })?;
        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (60, 40));

        desk.call(&Request::InputIdle)?;
        crate::type_text(&desk, "plain")?;
        desk.call(&Request::Guarded {
            layout_rev: 1,
            action: Box::new(Request::Type { text: "héllo".into(), delay_ms: None }),
        })?;
        assert!(desk
            .call(&Request::Guarded {
                layout_rev: 2,
                action: Box::new(Request::Type { text: "stale".into(), delay_ms: None }),
            })
            .is_err());
        assert!(desk.status().seat.is_none());

        desk.call(&Request::KeyCombo { keys: vec!["ctrl".into(), "s".into()] })?;

        assert!(desk.screenshot(Some(0), ImageFormat::Png, None, None, false).is_err());
        assert!(desk.capture(Some(Rect { x: 1, y: 0, width: u32::MAX, height: 1 }), false).is_err());

        let focus = desk.focused().unwrap()?;
        assert!(focus.contains("demo.app") && focus.contains("Hello") && focus.contains("42"));

        let commands: Vec<_> = mock.commands.try_iter().map(|args| args.join(" ")).collect();
        assert_eq!(
            commands,
            ["info", "move 50 30", "click 60 40 right 2", "type plain", "type héllo", "key ctrl+s", "focus"]
        );
        Ok(())
    }
}
