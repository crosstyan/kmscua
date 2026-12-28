mod input;

use std::io;
use std::ops::{Deref, DerefMut};
use std::os::unix::io::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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
use x11rb::reexports::x11rb_protocol::{parse_display::parse_display, xauth::get_auth};
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

use crate::{handedness::Handedness, Backend};
use input::Controls;

const TEARDOWN_TIMEOUT: Duration = Duration::from_millis(250);

type X11Conn = RustConnection<DeadlineStream>;

struct DeadlineStream {
    inner: DefaultStream,
    deadline: Arc<Mutex<Option<Instant>>>,
    shutdown_deadline: Arc<Mutex<Option<Instant>>>,
    poisoned: Arc<AtomicBool>,
}

impl DeadlineStream {
    fn effective_deadline(&self) -> Option<Instant> {
        let d1 = *self.deadline.lock().unwrap();
        let d2 = *self.shutdown_deadline.lock().unwrap();
        match (d1, d2) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn check_not_poisoned(&self) -> io::Result<()> {
        if self.poisoned.load(Ordering::Acquire) {
            return Err(io::Error::other("X11 connection retired after incomplete send"));
        }
        Ok(())
    }

    fn check_write_deadline(&self) -> io::Result<()> {
        self.check_not_poisoned()?;
        if self.effective_deadline().is_some_and(|dl| Instant::now() >= dl) {
            self.poisoned.store(true, Ordering::Release);
            return Err(io::Error::new(io::ErrorKind::TimedOut, "X11 request timed out"));
        }
        Ok(())
    }
}

impl Stream for DeadlineStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        use rustix::event::{poll, PollFd, PollFlags, Timespec};
        self.check_not_poisoned()?;
        let mut flags = PollFlags::empty();
        if mode.readable() {
            flags |= PollFlags::IN;
        }
        if mode.writable() {
            flags |= PollFlags::OUT;
        }
        let fd = self.inner.as_fd();
        let mut poll_fds = [PollFd::from_borrowed_fd(fd, flags)];
        loop {
            self.check_not_poisoned()?;
            let wait = match self.effective_deadline() {
                Some(dl) => {
                    let left = dl.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        if mode.writable() {
                            self.poisoned.store(true, Ordering::Release);
                        }
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "X11 request timed out"));
                    }
                    left.min(Duration::from_millis(25))
                }
                None => Duration::from_millis(25),
            };
            let ts = Timespec::try_from(wait).map_err(|_| io::Error::other("invalid poll timeout"))?;
            match poll(&mut poll_fds, Some(&ts)) {
                Ok(0) => continue,
                Ok(_) => return Ok(()),
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => {
                    if mode.writable() {
                        self.poisoned.store(true, Ordering::Release);
                    }
                    return Err(e.into());
                }
            }
        }
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.check_not_poisoned()?;
        // `DefaultStream` is non-blocking; enforcing deadlines in `poll()` avoids aborting a
        // non-blocking drain inside `write_all_vectored` while still bounding every wait.
        self.inner.read(buf, fd_storage)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.check_write_deadline()?;
        match self.inner.write(buf, fds) {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(e),
            Err(e) => {
                self.poisoned.store(true, Ordering::Release);
                Err(e)
            }
        }
    }

    fn write_vectored(&self, bufs: &[io::IoSlice<'_>], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.check_write_deadline()?;
        match self.inner.write_vectored(bufs, fds) {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(e),
            Err(e) => {
                self.poisoned.store(true, Ordering::Release);
                Err(e)
            }
        }
    }
}

fn connect_display(
    display: &str,
    deadline: Arc<Mutex<Option<Instant>>>,
    shutdown_deadline: Arc<Mutex<Option<Instant>>>,
    poisoned: Arc<AtomicBool>,
) -> Result<(X11Conn, usize)> {
    let parsed = parse_display(Some(display)).with_context(|| format!("parse X display {display}"))?;
    let screen = usize::from(parsed.screen);
    let mut last_err = None;
    for addr in parsed.connect_instruction() {
        match DefaultStream::connect(&addr) {
            Ok((inner, (family, address))) => {
                let (auth_name, auth_data) = get_auth(family, &address, parsed.display)
                    .unwrap_or(None)
                    .unwrap_or_else(|| (Vec::new(), Vec::new()));
                let stream = DeadlineStream { inner, deadline, shutdown_deadline, poisoned };
                let conn =
                    RustConnection::connect_to_stream_with_auth_info(stream, screen, auth_name, auth_data)
                        .with_context(|| format!("connect to X display {display}"))?;
                return Ok((conn, screen));
            }
            Err(e) => last_err = Some(e),
        }
    }
    match last_err {
        Some(e) => Err(e).with_context(|| format!("connect to X display {display}")),
        None => bail!("connect to X display {display}: no valid display address"),
    }
}

struct SessionSlot {
    state: Mutex<Option<Session>>,
    ready: Condvar,
}

struct SessionLease<'a> {
    slot: &'a SessionSlot,
    session: Option<Session>,
}

impl Deref for SessionLease<'_> {
    type Target = Session;
    fn deref(&self) -> &Session {
        self.session.as_ref().unwrap()
    }
}

impl DerefMut for SessionLease<'_> {
    fn deref_mut(&mut self) -> &mut Session {
        self.session.as_mut().unwrap()
    }
}

impl Drop for SessionLease<'_> {
    fn drop(&mut self) {
        if let Some(sess) = self.session.take() {
            // Clear the per-call stream deadline while still holding exclusive session ownership.
            sess.set_deadline_raw(None);
            let mut g = self.slot.state.lock().unwrap();
            *g = Some(sess);
            self.slot.ready.notify_all();
        }
    }
}

pub struct X11 {
    session: SessionSlot,
    cancelled: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    shutdown_deadline: Arc<Mutex<Option<Instant>>>,
    poisoned: Arc<AtomicBool>,
}

struct Session {
    conn: X11Conn,
    root: Window,
    capture: Capture,
    xfixes: bool,
    controls: Controls,
    cancelled: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    deadline: Arc<Mutex<Option<Instant>>>,
    poisoned: Arc<AtomicBool>,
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
        let deadline = Arc::new(Mutex::new(None));
        let shutdown_deadline = Arc::new(Mutex::new(None));
        let poisoned = Arc::new(AtomicBool::new(false));
        let (conn, index) =
            connect_display(&display, deadline.clone(), shutdown_deadline.clone(), poisoned.clone())?;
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
        let interrupted = Arc::new(AtomicBool::new(false));
        let session = Session {
            conn,
            root,
            capture,
            xfixes,
            controls: Controls::default(),
            cancelled: cancelled.clone(),
            interrupted: interrupted.clone(),
            deadline,
            poisoned: poisoned.clone(),
            started: Instant::now(),
            requests: 0,
        };
        Ok(Self {
            session: SessionSlot { state: Mutex::new(Some(session)), ready: Condvar::new() },
            cancelled,
            interrupted,
            shutdown_deadline,
            poisoned,
        })
    }

    fn cap_shutdown_deadline(&self, at: Instant) {
        let mut g = self.shutdown_deadline.lock().unwrap();
        *g = Some(g.map_or(at, |cur| cur.min(at)));
    }

    fn acquire(&self, deadline: Option<Instant>) -> Result<SessionLease<'_>> {
        let mut g = self.session.state.lock().unwrap();
        loop {
            ensure!(!self.cancelled.load(Ordering::Acquire), "X11 session closed");
            ensure!(!self.poisoned.load(Ordering::Acquire), "X11 connection retired after incomplete send");
            if let Some(mut sess) = g.take() {
                drop(g);
                if let Some(dl) = deadline {
                    if Instant::now() >= dl {
                        let _return = SessionLease { slot: &self.session, session: Some(sess) };
                        bail!("X11 request timed out");
                    }
                }
                sess.requests += 1;
                sess.set_deadline_raw(deadline);
                return Ok(SessionLease { slot: &self.session, session: Some(sess) });
            }
            let wait = match deadline {
                Some(dl) => {
                    let left = dl.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        bail!("X11 request timed out waiting for busy session");
                    }
                    left.min(Duration::from_millis(25))
                }
                None => Duration::from_millis(25),
            };
            let (next, _) = self.session.ready.wait_timeout(g, wait).unwrap();
            g = next;
        }
    }

    fn call_with_deadline(&self, req: &Request, deadline: Option<Instant>) -> Result<Reply> {
        use Request::*;
        let mut s = self.acquire(deadline)?;
        let data = match req {
            Status => json!(s.status()?),
            Displays => json!(s.status()?.displays),
            Cursor => json!(s.cursor()?.0),
            Screenshot { max_side, format, quality, cursor, region } => {
                let shot = s.grab(*region, cursor.unwrap_or(true))?;
                let (info, pixels) = finish(shot, *max_side, *format, *quality)?;
                return Ok(Reply::ok(json!(info), pixels));
            }
            InputIdle => {
                ensure!(s.controls.is_idle(), "input not idle: X11 keys or buttons still held");
                json!({"idle": true})
            }
            ReleaseAll => {
                s.release_from(0)?;
                json!({"idle": true})
            }
            Guarded { layout_rev, action } => {
                ensure!(
                    *layout_rev == 0,
                    "display layout changed since observation, take another screenshot"
                );
                if matches!(action.as_ref(), Request::PointerMove { .. }) {
                    ensure!(!s.controls.has_held_keys(), "input not idle: X11 keys still held");
                } else {
                    ensure!(s.controls.is_idle(), "input not idle: X11 keys or buttons still held");
                }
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
                            | Request::KeyHold { .. }
                            | Request::Type { .. }
                    ),
                    "expected one complete input gesture"
                );
                s.input(action)?;
                json!({})
            }
            _ => {
                s.input(req)?;
                json!({})
            }
        };
        Ok(Reply::ok(data, vec![]))
    }
}

impl Capture {
    fn shared(conn: &X11Conn, pixels: u32) -> Result<Self> {
        let version = conn.shm_query_version()?.reply()?;
        ensure!((version.major_version, version.minor_version) >= (1, 2), "MIT-SHM 1.2 unavailable");
        let len = pixels.checked_mul(4).context("screen too large")?;
        let id = conn.generate_id()?;
        let fd = conn.shm_create_segment(id, len, false)?.reply()?.shm_fd;
        let map = unsafe { MmapMut::map_mut(&fd)? };
        ensure!(map.len() >= len as usize, "truncated SHM segment");
        Ok(Self { id, map })
    }

    fn read(&mut self, conn: &X11Conn, root: Window, r: Rect) -> Result<ImageBuffer<Rgba<u8>, &mut [u8]>> {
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
            primary: true,
            desktop: Some(desktop),
            scale: 1.0,
        };
        Ok(Status {
            layout_rev: 0,
            seat: None,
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

impl Session {
    pub(super) fn set_deadline_raw(&self, dl: Option<Instant>) {
        *self.deadline.lock().unwrap() = dl;
    }
}

impl Backend for X11 {
    fn backend_info(&self) -> crate::backend::BackendInfo {
        crate::backend::BackendInfo::X11
    }

    fn sample(&self, region: Option<Rect>) -> Result<image::RgbaImage> {
        let mut s = self.acquire(None)?;
        kmscua_pixels::downscale_to(&s.grab(region, false)?.rgba, crate::backend::SAMPLE_SIZE)
    }

    fn call(&self, req: &Request) -> Result<Reply> {
        self.call_with_deadline(req, None)
    }

    fn call_timeout(&self, req: &Request, timeout: Duration) -> Result<Reply> {
        self.call_with_deadline(req, Some(Instant::now() + timeout))
    }

    fn interrupt_active(&self) {
        self.interrupted.store(true, Ordering::Release);
    }

    fn shutdown(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.interrupted.store(true, Ordering::Release);
        self.cap_shutdown_deadline(Instant::now() + TEARDOWN_TIMEOUT);
        self.session.ready.notify_all();
        if self.poisoned.load(Ordering::Acquire) {
            return;
        }
        let leased = {
            let mut g = self.session.state.lock().unwrap();
            g.take().map(|sess| SessionLease { slot: &self.session, session: Some(sess) })
        };
        if let Some(mut s) = leased {
            if s.controls.needs_release() {
                s.set_deadline_raw(Some(Instant::now() + TEARDOWN_TIMEOUT));
                let _ = s.release_from(0);
            }
        }
    }

    fn types_unicode(&self) -> bool {
        true
    }
    fn focused(&self) -> Option<Result<String>> {
        Some(self.acquire(None).and_then(|s| s.focus()))
    }
    fn handedness(&self) -> Option<Handedness> {
        Some(Handedness::normal("XTEST"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn deadline_stream_retires_after_write_timeout_but_not_read_timeout() -> Result<()> {
        let (client, _peer) = UnixStream::pair()?;
        let (inner, _) = DefaultStream::from_unix_stream(client)?;
        let deadline = Arc::new(Mutex::new(Some(Instant::now() + Duration::from_millis(20))));
        let shutdown_deadline = Arc::new(Mutex::new(None));
        let poisoned = Arc::new(AtomicBool::new(false));
        let stream = DeadlineStream {
            inner,
            deadline: deadline.clone(),
            shutdown_deadline,
            poisoned: poisoned.clone(),
        };

        // Read-only poll timeout does NOT poison the stream (send already completed).
        let read_err = stream.poll(PollMode::Readable).unwrap_err();
        assert_eq!(read_err.kind(), io::ErrorKind::TimedOut);
        assert!(!poisoned.load(Ordering::Acquire));

        // Write-path timeout after sequence reservation retires the connection.
        *deadline.lock().unwrap() = Some(Instant::now());
        let mut fds = Vec::new();
        let write_err = stream.write(b"x", &mut fds).unwrap_err();
        assert_eq!(write_err.kind(), io::ErrorKind::TimedOut);
        assert!(poisoned.load(Ordering::Acquire));

        // Clearing the deadline cannot revive a retired connection.
        *deadline.lock().unwrap() = None;
        let next_err = stream.poll(PollMode::Readable).unwrap_err();
        assert!(next_err.to_string().contains("retired after incomplete send"), "{next_err}");
        Ok(())
    }
}
