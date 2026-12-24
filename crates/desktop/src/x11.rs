mod input;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use image::{ImageBuffer, Rgba};
use kmscua::{CursorInfo, DisplayInfo, Rect, Reply, Request, Status};
use kmscua_pixels::{clamp_rect, composite_cursor, finish, Shot};
use memmap2::MmapMut;
use serde_json::json;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{self, AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

use crate::{handedness::Handedness, Backend};
use input::Controls;

pub struct X11 {
    session: Mutex<Session>,
    cancelled: Arc<AtomicBool>,
}

struct Session {
    conn: RustConnection,
    root: Window,
    capture: Capture,
    xfixes: bool,
    controls: Controls,
    cancelled: Arc<AtomicBool>,
    started: Instant,
    requests: u64,
}

struct Capture {
    id: u32,
    map: MmapMut,
}

impl X11 {
    pub fn open(name: &str) -> Result<Self> {
        let display = if name == "env" {
            std::env::var("DISPLAY").context("--x11 env requires DISPLAY")?
        } else {
            name.to_owned()
        };
        ensure!(!display.trim().is_empty(), "specify an X display");
        let (conn, index) = RustConnection::connect(Some(&display))
            .with_context(|| format!("connect to X display {display}"))?;
        let setup = conn.setup();
        let screen = &setup.roots[index];
        let root = screen.root;
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == screen.root_visual)
            .context("missing X root visual")?;
        ensure!(
            setup.image_byte_order == ImageOrder::LSB_FIRST
                && setup
                    .pixmap_formats
                    .iter()
                    .any(|f| f.depth == screen.root_depth && f.bits_per_pixel == 32)
                && (visual.red_mask, visual.green_mask, visual.blue_mask) == (0xff0000, 0xff00, 0xff),
            "expected a little-endian BGRX screen, use Xvfb at depth 24"
        );
        use x11rb::protocol::xtest::ConnectionExt as _;
        conn.xtest_get_version(2, 2)?.reply().context("XTEST is required")?;
        let xfixes = conn.extension_information("XFIXES")?.is_some()
            && conn.xfixes_query_version(5, 0)?.reply().is_ok();
        let size = u32::from(screen.width_in_pixels) * u32::from(screen.height_in_pixels);
        let capture = Capture::shared(&conn, size).context("X11 capture requires local MIT-SHM 1.2")?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let session = Session {
            conn,
            root,
            capture,
            xfixes,
            controls: Controls::default(),
            cancelled: cancelled.clone(),
            started: Instant::now(),
            requests: 0,
        };
        Ok(Self { session: Mutex::new(session), cancelled })
    }
}

impl Capture {
    fn shared(conn: &RustConnection, pixels: u32) -> Result<Self> {
        let version = conn.shm_query_version()?.reply()?;
        ensure!((version.major_version, version.minor_version) >= (1, 2), "MIT-SHM 1.2 unavailable");
        let len = pixels.checked_mul(4).context("screen too large")?;
        let id = conn.generate_id()?;
        let fd = conn.shm_create_segment(id, len, false)?.reply()?.shm_fd;
        let map = unsafe { MmapMut::map_mut(&fd)? };
        ensure!(map.len() >= len as usize, "truncated SHM segment");
        Ok(Self { id, map })
    }

    fn read(
        &mut self,
        conn: &RustConnection,
        root: Window,
        r: Rect,
    ) -> Result<ImageBuffer<Rgba<u8>, &mut [u8]>> {
        let x = i16::try_from(r.x)?;
        let y = i16::try_from(r.y)?;
        let (w, h) = (u16::try_from(r.width)?, u16::try_from(r.height)?);
        let len = usize::from(w) * usize::from(h) * 4;
        let format = ImageFormat::Z_PIXMAP;
        ensure!(len <= self.map.len(), "X screen grew beyond its SHM segment, restart cua");
        let reply = conn.shm_get_image(root, x, y, w, h, !0, format.into(), self.id, 0)?.reply()?;
        ensure!(reply.size as usize == len, "unexpected SHM stride");
        let data = &mut self.map[..len];
        for pixel in data.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        ImageBuffer::from_raw(r.width, r.height, data).context("invalid X11 image")
    }
}

impl Session {
    fn desktop(&self) -> Result<Rect> {
        let g = self.conn.get_geometry(self.root)?.reply()?;
        Ok(Rect { x: 0, y: 0, width: g.width.into(), height: g.height.into() })
    }

    fn status(&self) -> Result<Status> {
        let desktop = self.desktop()?;
        let screen = DisplayInfo {
            name: "screen".into(),
            crtc_id: 0,
            connector_id: 0,
            x: 0,
            y: 0,
            width: desktop.width,
            height: desktop.height,
            refresh_hz: 0,
            active: true,
            desktop: Some(desktop),
            scale: 1.0,
        };
        Ok(Status {
            layout_rev: 0,
            version: env!("CARGO_PKG_VERSION").into(),
            build_id: env!("KMSCUA_BUILD_ID").into(),
            build: env!("KMSCUA_BUILD").into(),
            uptime_s: self.started.elapsed().as_secs(),
            gpu_driver: None,
            displays: vec![screen],
            desktop,
            layout: None,
            pointer_device: "xtest".into(),
            keyboard_device: "xtest".into(),
            pen_device: String::new(),
            cursor_supported: self.xfixes,
            requests_served: self.requests,
        })
    }

    fn cursor(&self) -> Result<(CursorInfo, Vec<u32>)> {
        if self.xfixes {
            let c = self.conn.xfixes_get_cursor_image()?.reply()?;
            return Ok((
                CursorInfo {
                    visible: c.width > 0 && c.height > 0,
                    x: i32::from(c.x) - i32::from(c.xhot),
                    y: i32::from(c.y) - i32::from(c.yhot),
                    hot_x: c.xhot.into(),
                    hot_y: c.yhot.into(),
                    width: c.width.into(),
                    height: c.height.into(),
                },
                c.cursor_image,
            ));
        }
        let p = self.conn.query_pointer(self.root)?.reply()?;
        Ok((
            CursorInfo {
                visible: true,
                x: p.root_x.into(),
                y: p.root_y.into(),
                hot_x: 0,
                hot_y: 0,
                width: 0,
                height: 0,
            },
            vec![],
        ))
    }

    fn grab(&mut self, region: Option<Rect>, cursor: bool) -> Result<Shot<&mut [u8]>> {
        let start = Instant::now();
        let full = self.desktop()?;
        let rect = clamp_rect(region.unwrap_or(full), full.width, full.height)
            .context("region outside the X screen")?;
        let pointer = (cursor && self.xfixes).then(|| self.cursor()).transpose()?;
        let mut rgba = self.capture.read(&self.conn, self.root, rect)?;
        let cursor = pointer.map(|(info, pixels)| {
            composite_cursor(&mut rgba, &rect, &info, &pixels);
            info
        });
        Ok(Shot { rgba, cursor, origin: (rect.x, rect.y), grab_ms: start.elapsed().as_secs_f32() * 1000.0 })
    }

    fn focus(&self) -> Result<String> {
        let mut window = self.conn.get_input_focus()?.reply()?.focus;
        if window == 1 {
            window = self.conn.query_pointer(self.root)?.reply()?.child;
        }
        if window == x11rb::NONE || window == self.root {
            return Ok("No focused X window".into());
        }
        let name = self.conn.intern_atom(true, b"_NET_WM_NAME")?.reply()?.atom;
        for _ in 0..64 {
            for atom in [name, AtomEnum::WM_NAME.into()] {
                if atom == x11rb::NONE {
                    continue;
                }
                let r = self.conn.get_property(false, window, atom, AtomEnum::ANY, 0, 1024)?.reply()?;
                if !r.value.is_empty() {
                    return Ok(format!("window: {window:#x}\ntitle: {}", String::from_utf8_lossy(&r.value)));
                }
            }
            let parent = self.conn.query_tree(window)?.reply()?.parent;
            if parent == self.root || parent == x11rb::NONE {
                break;
            }
            window = parent;
        }
        Ok(format!("window: {window:#x}"))
    }
}

impl X11 {
    fn session(&self) -> Result<std::sync::MutexGuard<'_, Session>> {
        let mut s = self.session.lock().unwrap();
        ensure!(!self.cancelled.load(Ordering::Relaxed), "X11 session closed");
        s.requests += 1;
        Ok(s)
    }
}

impl Backend for X11 {
    fn sample(&self, region: Option<Rect>) -> Result<image::RgbaImage> {
        let mut s = self.session()?;
        kmscua_pixels::downscale_to(&s.grab(region, false)?.rgba, crate::backend::SAMPLE_SIZE)
    }

    fn call(&self, req: &Request) -> Result<Reply> {
        use Request::*;
        let mut s = self.session()?;
        let data = match req {
            Status => json!(s.status()?),
            Displays => json!(s.status()?.displays),
            Cursor => json!(s.cursor()?.0),
            Screenshot { max_side, format, quality, cursor, region } => {
                let shot = s.grab(*region, cursor.unwrap_or(true))?;
                let (info, pixels) = finish(shot, *max_side, *format, *quality)?;
                return Ok(Reply::ok(json!(info), pixels));
            }
            _ => {
                s.input(req)?;
                json!({})
            }
        };
        Ok(Reply::ok(data, vec![]))
    }

    fn shutdown(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Ok(mut s) = self.session.try_lock() {
            let _ = s.release_from(0);
        }
    }

    fn types_unicode(&self) -> bool {
        true
    }
    fn focused(&self) -> Option<Result<String>> {
        Some(self.session.lock().unwrap().focus())
    }
    fn handedness(&self) -> Option<Handedness> {
        Some(Handedness::normal("XTEST"))
    }
}
