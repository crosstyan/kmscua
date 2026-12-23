//! First-class [`Backend`] for an isolated `private-desktop/start` Sway session.
//!
//! All capture and input stay on the session directory's `control.sock` Unix
//! socket, never touching the physical seat, host compositor, or `cuad`.

use std::io::{Cursor, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{DynamicImage, ImageEncoder, ImageFormat as ImgFmt, ImageReader, RgbaImage};
use kmscua_proto::{
    sample_stroke, Button, CursorInfo, DisplayInfo, Header, ImageFormat, PenPoint, Rect, Reply,
    Request, ScreenshotInfo, Status,
};
use serde_json::json;

use crate::backend::Backend;
use crate::handedness::Handedness;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRAME_BYTES: u64 = 80 << 20;

/// Client for a `private-desktop/start` session directory.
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
    /// Open and validate a `private-desktop/start` session directory.
    ///
    /// Requires the directory to be owned by the current user with mode `0700`
    /// and pins the inode of `control.sock` against replacement.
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
            region: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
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

    /// Geometry of the private Sway headless output (`0, 0, width, height`).
    pub fn region(&self) -> Rect {
        self.region
    }

    /// Path to the session directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Send a raw command array over `control.sock` and read a bounded response.
    pub fn request(&self, args: &[&str], limit: u64) -> Result<Vec<u8>> {
        self.request_with_timeout(args, limit, DEFAULT_TIMEOUT)
    }

    /// Send a raw command array with an explicit read/write timeout.
    pub fn request_with_timeout(
        &self,
        args: &[&str],
        limit: u64,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let path = self.dir.join("control.sock");
        ensure!(
            path.symlink_metadata()?.ino() == self.inode,
            "private session replaced"
        );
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

    /// Capture a frame and decode it as RGBA8 with strict dimension limits.
    pub fn decode_frame_rgba(&self) -> Result<RgbaImage> {
        let png = self.request(&["frame"], MAX_FRAME_BYTES)?;
        let mut reader = ImageReader::with_format(Cursor::new(png), ImgFmt::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(self.region.width);
        limits.max_image_height = Some(self.region.height);
        reader.limits(limits);
        let frame = reader.decode()?.into_rgba8();
        ensure!(
            frame.dimensions() == (self.region.width, self.region.height),
            "private desktop changed size"
        );
        Ok(frame)
    }

    /// Query the raw JSON from `["focus"]`.
    pub fn focus_json(&self) -> Result<serde_json::Value> {
        let raw = self.request(&["focus"], 65536)?;
        serde_json::from_slice(&raw).context("decode private desktop focus JSON")
    }

    /// Return the currently focused Sway window ID, if any.
    pub fn focused_window_id(&self) -> Result<Option<u64>> {
        let info = self.focus_json()?;
        Ok(info["id"].as_u64())
    }

    /// Send an input command guarded by an expected Sway window ID.
    pub fn guarded_request(&self, window_id: u64, args: &[&str]) -> Result<()> {
        let id = window_id.to_string();
        let mut cmd = Vec::with_capacity(args.len() + 2);
        cmd.push("guard");
        cmd.push(id.as_str());
        cmd.extend_from_slice(args);
        ensure!(
            self.request(&cmd, 16)? == b"OK\n",
            "unexpected private input acknowledgement"
        );
        Ok(())
    }

    fn send_ok(&self, args: &[&str]) -> Result<()> {
        ensure!(
            self.request(args, 16)? == b"OK\n",
            "unexpected private input acknowledgement"
        );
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
                "pen point ({}, {}) outside private desktop", p.x, p.y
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
        Ok(Self::ok_reply(json!({}), Vec::new()))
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
            desktop: Some(self.region),
            scale: 1.0,
        }
    }

    fn status(&self) -> Status {
        Status {
            layout_rev: 1,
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
            cursor_supported: false,
            requests_served: self.requests_served.load(Ordering::Relaxed),
            record_codec: None,
            record_dir: None,
        }
    }

    fn ok_reply(data: serde_json::Value, payload: Vec<u8>) -> Reply {
        Reply {
            header: Header {
                ok: true,
                error: None,
                data,
                bytes: payload.len() as u64,
            },
            payload,
        }
    }

    fn button_name(b: Button) -> &'static str {
        match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        }
    }

    fn screenshot(
        &self,
        max_side: Option<u32>,
        format: ImageFormat,
        quality: Option<u8>,
        region: Option<Rect>,
    ) -> Result<Reply> {
        let t0 = Instant::now();
        let rgba = self.decode_frame_rgba()?;
        let grab_ms = t0.elapsed().as_secs_f32() * 1000.0;

        let t1 = Instant::now();
        let (origin_x, origin_y, src_w, src_h, mut img) = if let Some(r) = region {
            ensure!(
                r.x >= 0
                    && r.y >= 0
                    && r.width > 0
                    && r.height > 0
                    && (r.x as u32).checked_add(r.width).is_some_and(|e| e <= self.region.width)
                    && (r.y as u32).checked_add(r.height).is_some_and(|e| e <= self.region.height),
                "screenshot region outside private desktop ({}x{})",
                self.region.width,
                self.region.height
            );
            let cropped = image::imageops::crop_imm(&rgba, r.x as u32, r.y as u32, r.width, r.height).to_image();
            (r.x, r.y, r.width, r.height, DynamicImage::ImageRgba8(cropped))
        } else {
            (
                0,
                0,
                self.region.width,
                self.region.height,
                DynamicImage::ImageRgba8(rgba),
            )
        };

        if let Some(limit) = max_side {
            ensure!(limit > 0, "max_side must be > 0");
            if src_w.max(src_h) > limit {
                img = img.thumbnail(limit, limit);
            }
        }
        let (width, height) = (img.width(), img.height());

        let mut payload = Vec::new();
        match format {
            ImageFormat::Png => {
                let rgb = img.to_rgb8();
                PngEncoder::new(&mut payload).write_image(
                    rgb.as_raw(),
                    width,
                    height,
                    image::ExtendedColorType::Rgb8,
                )?;
            }
            ImageFormat::Jpeg => {
                let q = quality.unwrap_or(85).clamp(1, 100);
                let rgb = img.to_rgb8();
                JpegEncoder::new_with_quality(&mut payload, q).encode_image(&rgb)?;
            }
        }
        let encode_ms = t1.elapsed().as_secs_f32() * 1000.0;
        let info = ScreenshotInfo {
            width,
            height,
            source_width: src_w,
            source_height: src_h,
            scale: src_w.max(src_h) as f32 / width.max(height).max(1) as f32,
            origin_x,
            origin_y,
            mime: format.mime().into(),
            cursor: None,
            grab_ms,
            encode_ms,
        };
        let mut data = serde_json::to_value(info)?;
        data["layout_rev"] = json!(1u64);
        Ok(Self::ok_reply(data, payload))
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
    fn call(&self, req: &Request) -> Result<Reply> {
        self.requests_served.fetch_add(1, Ordering::Relaxed);
        match req {
            Request::Ping => Ok(Self::ok_reply(json!({}), Vec::new())),
            Request::Status => Ok(Self::ok_reply(serde_json::to_value(self.status())?, Vec::new())),
            Request::Displays => Ok(Self::ok_reply(
                serde_json::to_value(vec![self.display_info()])?,
                Vec::new(),
            )),
            Request::Cursor => {
                let (x, y) = *self.pointer.lock().unwrap();
                let info = CursorInfo {
                    visible: true,
                    x,
                    y,
                    hot_x: 0,
                    hot_y: 0,
                    width: 0,
                    height: 0,
                };
                Ok(Self::ok_reply(serde_json::to_value(info)?, Vec::new()))
            }
            Request::Screenshot {
                max_side,
                format,
                quality,
                region,
                ..
            } => self.screenshot(*max_side, *format, *quality, *region),
            Request::PointerMove { x, y } => {
                self.send_ok(&["move", &x.to_string(), &y.to_string()])?;
                *self.pointer.lock().unwrap() = (*x, *y);
                Ok(Self::ok_reply(json!({}), Vec::new()))
            }
            Request::Click {
                x,
                y,
                button,
                count,
                modifiers,
            } => {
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
                Ok(Self::ok_reply(json!({}), Vec::new()))
            }
            Request::PenClick { x, y, pressure, tilt_x, tilt_y, eraser, modifiers } => {
                let point = PenPoint { x: *x, y: *y, pressure: *pressure, tilt_x: *tilt_x, tilt_y: *tilt_y };
                self.pen(&[point], false, None, *eraser, modifiers)
            }
            Request::PenStroke { points, eraser, smooth, duration, modifiers } => {
                self.pen(points, *smooth, *duration, *eraser, modifiers)
            }
            Request::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                modifiers,
                ..
            } => {
                ensure!(
                    modifiers.is_empty(),
                    "private desktop does not support modifier keys on drag"
                );
                self.send_ok(&[
                    "drag",
                    &from_x.to_string(),
                    &from_y.to_string(),
                    &to_x.to_string(),
                    &to_y.to_string(),
                    Self::button_name(*button),
                ])?;
                *self.pointer.lock().unwrap() = (*to_x, *to_y);
                Ok(Self::ok_reply(json!({}), Vec::new()))
            }
            Request::Scroll {
                x,
                y,
                dx,
                dy,
                modifiers,
            } => {
                ensure!(
                    modifiers.is_empty(),
                    "private desktop does not support modifier keys on scroll"
                );
                self.send_ok(&[
                    "scroll",
                    &x.to_string(),
                    &y.to_string(),
                    &dx.to_string(),
                    &dy.to_string(),
                ])?;
                *self.pointer.lock().unwrap() = (*x, *y);
                Ok(Self::ok_reply(json!({}), Vec::new()))
            }
            Request::KeyCombo { keys } => {
                ensure!(!keys.is_empty(), "key combo cannot be empty");
                self.send_ok(&["key", &keys.join("+")])?;
                Ok(Self::ok_reply(json!({}), Vec::new()))
            }
            Request::Type { text, .. } => {
                self.send_ok(&["type", text])?;
                Ok(Self::ok_reply(json!({}), Vec::new()))
            }
            Request::Guarded { action, .. } => self.call(action),
            Request::Wake => bail!("wake is not supported on a private desktop"),
            Request::SetLayout { .. } => bail!("layout is not supported on a private desktop"),
            Request::RecordStart { .. } | Request::RecordStop | Request::RecordStatus => {
                bail!("recording is not supported on a private desktop")
            }
            Request::PointerButton { .. } | Request::Key { .. } | Request::KeyHold { .. } => {
                bail!("low-level press/release/hold is not supported on a private desktop")
            }
            Request::Stream { .. } | Request::ActivityWatch => {
                bail!("stream and activity watch are only supported on physical cuad")
            }
        }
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
            "can_record": false,
            "buttons": buttons,
            "notes": [],
        });
        serde_json::to_string_pretty(&report).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread;

    struct MockPrivate {
        dir: PathBuf,
        stop: Arc<AtomicBool>,
        commands: Arc<Mutex<Vec<Vec<String>>>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockPrivate {
        fn start(width: u32, height: u32) -> Self {
            Self::with_tablet(width, height, false)
        }

        fn with_tablet(width: u32, height: u32, tablet: bool) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "kmscua-priv-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let sock = dir.join("control.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            listener.set_nonblocking(true).unwrap();

            // Pre-encode a synthetic PNG with a red square at (40..80, 20..60).
            let img = image::RgbImage::from_fn(width, height, |x, y| {
                if (40..80).contains(&x) && (20..60).contains(&y) {
                    image::Rgb([240, 20, 20])
                } else {
                    image::Rgb([16, 32, 64])
                }
            });
            let mut png = Vec::new();
            PngEncoder::new(&mut png)
                .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgb8)
                .unwrap();

            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = stop.clone();
            let commands = Arc::new(Mutex::new(Vec::new()));
            let commands_bg = commands.clone();

            let handle = thread::spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut body = Vec::new();
                            let _ = stream.read_to_end(&mut body);
                            let args: Vec<String> = serde_json::from_slice(&body).unwrap();
                            commands_bg.lock().unwrap().push(args.clone());
                            let resp = match args.first().map(String::as_str) {
                                Some("info") => {
                                    let mut out = b"+".to_vec();
                                    out.extend_from_slice(
                                        json!({"backend":"sway","width":width,"height":height,"tablet":tablet})
                                            .to_string()
                                            .as_bytes(),
                                    );
                                    out
                                }
                                Some("focus") => {
                                    let mut out = b"+".to_vec();
                                    out.extend_from_slice(
                                        json!({"id":42,"pid":1234,"app_id":"demo.app","title":"Hello"})
                                            .to_string()
                                            .as_bytes(),
                                    );
                                    out
                                }
                                Some("frame") => {
                                    let mut out = Vec::with_capacity(1 + png.len());
                                    out.push(b'+');
                                    out.extend_from_slice(&png);
                                    out
                                }
                                Some("move" | "click" | "drag" | "scroll" | "key" | "type" | "pen") => {
                                    b"+OK\n".to_vec()
                                }
                                _ => b"-unknown command".to_vec(),
                            };
                            let _ = stream.write_all(&resp);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                dir,
                stop,
                commands,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockPrivate {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn private_pen_sends_one_validated_timeline() -> Result<()> {
        let mock = MockPrivate::with_tablet(320, 200, true);
        let desk = PrivateDesktop::open(&mock.dir)?;
        assert!(desk.supports_pen());
        assert!(!desk.status().pen_device.is_empty());
        let p = PenPoint { x: 2, y: 3, pressure: 0.25, tilt_x: 1, tilt_y: -3 };
        let end = PenPoint { x: 80, y: 10, pressure: 1.0, ..p };
        assert!(desk.pen(&[p], false, None, false, &["shift".into()]).is_err());
        assert!(desk.pen(&[p, PenPoint { x: -1, ..end }], true, None, false, &[]).is_err());
        desk.call(&Request::PenStroke {
            points: vec![p, end], smooth: true, duration: Some(0.125), eraser: true, modifiers: vec![],
        })?;
        let commands = mock.commands.lock().unwrap();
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
        let mock = MockPrivate::start(320, 200);
        let desk = PrivateDesktop::open(&mock.dir)?;
        assert!(desk.types_unicode());
        assert!(desk.handedness().is_some_and(|h| !h.swapped));

        let status: Status = desk.call(&Request::Status)?.data()?;
        assert_eq!(status.layout_rev, 1);
        assert!(status.pen_device.is_empty());
        let err = desk.call(&Request::PenStroke {
            points: vec![kmscua_proto::PenPoint { x: 5, y: 7, pressure: 0.5, tilt_x: 0, tilt_y: 0 }],
            smooth: false, duration: None, eraser: true, modifiers: vec![],
        }).unwrap_err();
        assert!(err.to_string().contains("stylus input requires cuad"));
        assert_eq!(status.pointer_device, "private-sway-pointer");
        assert_eq!(status.keyboard_device, "private-sway-keyboard");
        assert_eq!(status.displays.len(), 1);
        assert_eq!(status.displays[0].name, "SWAY-1");
        assert_eq!(
            status.displays[0].desktop,
            Some(Rect { x: 0, y: 0, width: 320, height: 200 })
        );

        let displays: Vec<DisplayInfo> = desk.call(&Request::Displays)?.data()?;
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].name, "SWAY-1");

        // Initial cursor is (0, 0).
        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (0, 0));

        // Direct pointer/keyboard input without requiring focused window ID.
        desk.call(&Request::PointerMove { x: 50, y: 30 })?;
        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (50, 30));

        desk.call(&Request::Click {
            x: 60,
            y: 40,
            button: Button::Right,
            count: 2,
            modifiers: vec![],
        })?;
        let cur: CursorInfo = desk.call(&Request::Cursor)?.data()?;
        assert_eq!((cur.x, cur.y), (60, 40));

        desk.call(&Request::Guarded {
            layout_rev: 1,
            action: Box::new(Request::Type {
                text: "héllo".into(),
                delay_ms: None,
            }),
        })?;

        desk.call(&Request::KeyCombo {
            keys: vec!["ctrl".into(), "s".into()],
        })?;

        // Screenshot with crop and JPEG downscale.
        let reply = desk.call(&Request::Screenshot {
            max_side: Some(160),
            format: ImageFormat::Jpeg,
            quality: Some(80),
            cursor: Some(false),
            region: Some(Rect { x: 40, y: 20, width: 40, height: 40 }),
        })?;
        let info: ScreenshotInfo = reply.data()?;
        assert_eq!((info.width, info.height), (40, 40));
        assert_eq!((info.origin_x, info.origin_y), (40, 20));
        assert_eq!(reply.header.data["layout_rev"].as_u64(), Some(1));
        let decoded = image::load_from_memory_with_format(&reply.payload, ImgFmt::Jpeg)?.to_rgb8();
        assert_eq!(decoded.dimensions(), (40, 40));
        assert!(decoded.get_pixel(20, 20)[0] > 200);

        // Downscaled full-screen PNG.
        let full = desk.call(&Request::Screenshot {
            max_side: Some(160),
            format: ImageFormat::Png,
            quality: None,
            cursor: None,
            region: None,
        })?;
        let full_info: ScreenshotInfo = full.data()?;
        assert_eq!((full_info.width, full_info.height), (160, 100));
        assert_eq!(full_info.source_width, 320);

        // Focused text formatting.
        let focus = desk.focused().unwrap()?;
        assert!(focus.contains("demo.app") && focus.contains("Hello") && focus.contains("42"));

        // Verify direct commands (no "guard" prefix) were sent to control.sock.
        let cmds = mock.commands.lock().unwrap();
        assert!(cmds.iter().any(|c| c == &["click", "60", "40", "right", "2"]));
        assert!(cmds.iter().any(|c| c == &["type", "héllo"]));
        assert!(cmds.iter().any(|c| c == &["key", "ctrl+s"]));
        Ok(())
    }
}
