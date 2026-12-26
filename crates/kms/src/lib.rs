use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

mod listener;
pub use listener::Listener;
pub mod stream;
mod stroke;
pub use stroke::sample_stroke;

pub const DEFAULT_SOCKET: &str = "/run/kmscua/cuad.sock";
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

impl ImageFormat {
    pub fn mime(self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct PenPoint {
    pub x: i32,
    pub y: i32,
    #[serde(default = "half")]
    pub pressure: f32,
    #[serde(default)]
    pub tilt_x: i32,
    #[serde(default)]
    pub tilt_y: i32,
}

pub const MAX_PEN_POINTS: usize = 1024;

impl PenPoint {
    pub fn validate(&self) -> Result<()> {
        if !(0.0..=1.0).contains(&self.pressure) {
            bail!("pressure must be in 0..=1");
        }
        if !(-64..=63).contains(&self.tilt_x) || !(-64..=63).contains(&self.tilt_y) {
            bail!("tilt_x and tilt_y must be integers in -64..=63");
        }
        Ok(())
    }
}

pub fn validate_stroke(points: &[PenPoint], duration: Option<f32>) -> Result<()> {
    if !(1..=MAX_PEN_POINTS).contains(&points.len()) {
        bail!("pen_stroke needs 1 to {MAX_PEN_POINTS} points");
    }
    if let Some(seconds) = duration {
        if !(0.01..=10.0).contains(&seconds) || points.len() == 1 {
            bail!("duration requires at least two points and 0.01 to 10 seconds");
        }
    }
    for (i, p) in points.iter().enumerate() {
        p.validate().with_context(|| format!("points[{i}]"))?;
    }
    Ok(())
}

fn half() -> f32 {
    0.5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Status,
    Displays,
    Stream {
        fps: u8,
    },
    ActivityWatch,
    InputIdle,
    ReleaseAll,
    Guarded {
        layout_rev: u64,
        action: Box<Request>,
    },
    Screenshot {
        #[serde(default)]
        max_side: Option<u32>,
        #[serde(default)]
        format: ImageFormat,
        #[serde(default)]
        quality: Option<u8>,
        #[serde(default)]
        cursor: Option<bool>,
        #[serde(default)]
        region: Option<Rect>,
    },
    Cursor,
    PointerMove {
        x: i32,
        y: i32,
    },
    PointerButton {
        button: Button,
        down: bool,
    },
    Click {
        x: i32,
        y: i32,
        #[serde(default)]
        button: Button,
        #[serde(default = "one")]
        count: u32,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        #[serde(default)]
        button: Button,
        #[serde(default = "drag_steps")]
        steps: u32,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    PenClick {
        x: i32,
        y: i32,
        #[serde(default = "half")]
        pressure: f32,
        #[serde(default)]
        tilt_x: i32,
        #[serde(default)]
        tilt_y: i32,
        #[serde(default)]
        eraser: bool,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    PenStroke {
        points: Vec<PenPoint>,
        #[serde(default)]
        smooth: bool,
        #[serde(default)]
        duration: Option<f32>,
        #[serde(default)]
        eraser: bool,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Scroll {
        x: i32,
        y: i32,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Key {
        code: u16,
        down: bool,
    },
    KeyCombo {
        keys: Vec<String>,
    },
    KeyHold {
        keys: Vec<String>,
        seconds: f32,
    },
    Type {
        text: String,
        #[serde(default)]
        delay_ms: Option<u32>,
    },
    Wake,
    SetLayout {
        monitors: Vec<LayoutMonitor>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LayoutMonitor {
    pub connector: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub primary: bool,
}

fn one() -> u32 {
    1
}
fn drag_steps() -> u32 {
    12
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub name: String,
    pub crtc_id: u32,
    pub connector_id: u32,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub active: bool,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub desktop: Option<Rect>,
    #[serde(default = "one_f32")]
    pub scale: f32,
}

fn one_f32() -> f32 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorInfo {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotInfo {
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub scale: f32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub mime: String,
    pub cursor: Option<CursorInfo>,
    pub grab_ms: f32,
    pub encode_ms: f32,
    #[serde(default)]
    pub layout_rev: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub layout_rev: u64,
    #[serde(default)]
    pub seat: Option<String>,
    pub version: String,
    #[serde(default)]
    pub build_id: String,
    #[serde(default)]
    pub build: String,
    pub uptime_s: u64,
    pub gpu_driver: Option<String>,
    pub displays: Vec<DisplayInfo>,
    pub desktop: Rect,
    #[serde(default)]
    pub layout: Option<String>,
    pub pointer_device: String,
    pub keyboard_device: String,
    #[serde(default)]
    pub pen_device: String,
    pub cursor_supported: bool,
    pub requests_served: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub data: serde_json::Value,
    #[serde(default)]
    pub bytes: u64,
}

pub fn write_frame<W: Write>(w: &mut W, json: &[u8], payload: &[u8]) -> Result<()> {
    let len = u32::try_from(json.len()).context("frame too large")?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(json)?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    w.flush()?;
    Ok(())
}

pub fn read_json_frame<R: Read>(r: &mut R) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).context("read frame length")?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame of {len} bytes exceeds limit");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).context("read frame body")?;
    Ok(buf)
}

#[derive(Debug)]
pub struct Reply {
    pub header: Header,
    pub payload: Vec<u8>,
}

impl Reply {
    pub fn ok(data: serde_json::Value, payload: Vec<u8>) -> Self {
        Self { header: Header { ok: true, error: None, data, bytes: payload.len() as u64 }, payload }
    }

    pub fn into_result(self) -> Result<Reply> {
        if self.header.ok {
            Ok(self)
        } else {
            bail!(
                "{}",
                self.header.error.unwrap_or_else(|| "daemon returned an error without a message".into())
            )
        }
    }

    pub fn data<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_value(self.header.data.clone()).context("decode reply data")
    }
}

/// Sticky, single-call cancellation handle for an active Unix socket request.
///
/// Once cancelled, `is_cancelled()` stays `true` permanently and any attached
/// `UnixStream` is shut down immediately in both directions. At most one active
/// call may attach to a given `CancelHandle` at a time.
#[derive(Clone, Default)]
pub struct CancelHandle {
    inner: Arc<CancelInner>,
}

#[derive(Default)]
struct CancelInner {
    cancelled: AtomicBool,
    state: Mutex<CancelSlot>,
}

#[derive(Default)]
struct CancelSlot {
    reserved: bool,
    stream: Option<UnixStream>,
}

struct ReserveGuard<'a>(&'a CancelHandle);

impl Drop for ReserveGuard<'_> {
    fn drop(&mut self) {
        let mut slot = self.0.inner.state.lock().unwrap();
        slot.stream.take();
        slot.reserved = false;
    }
}

struct StreamGuard<'a>(&'a CancelHandle);

impl Drop for StreamGuard<'_> {
    fn drop(&mut self) {
        self.0.inner.state.lock().unwrap().stream.take();
    }
}

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        if let Some(stream) = self.inner.state.lock().unwrap().stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn reserve(&self) -> Result<ReserveGuard<'_>> {
        let mut slot = self.inner.state.lock().unwrap();
        if self.is_cancelled() {
            bail!("request cancelled");
        }
        if slot.reserved {
            bail!("cancel handle is already attached to an active call");
        }
        slot.reserved = true;
        Ok(ReserveGuard(self))
    }

    fn attach_stream(&self, stream: &UnixStream) -> Result<StreamGuard<'_>> {
        let mut slot = self.inner.state.lock().unwrap();
        if self.is_cancelled() {
            let _ = stream.shutdown(Shutdown::Both);
            bail!("request cancelled");
        }
        if slot.stream.is_some() {
            let _ = stream.shutdown(Shutdown::Both);
            bail!("cancel handle is already attached to an active call");
        }
        slot.stream = Some(stream.try_clone().context("clone client socket for cancellation")?);
        Ok(StreamGuard(self))
    }
}

pub fn request_timeout(req: &Request) -> Duration {
    match req {
        Request::Guarded { action, .. } => request_timeout(action),
        Request::KeyHold { seconds, .. } => {
            let secs = if seconds.is_finite() { seconds.clamp(0.0, 100.0) } else { 0.0 };
            Duration::from_secs_f32(secs + 20.0)
        }
        Request::PenStroke { duration, .. } => {
            let secs = duration.filter(|d| d.is_finite()).unwrap_or(10.0).clamp(0.0, 10.0);
            Duration::from_secs_f32(secs + 20.0)
        }
        Request::Drag { steps, .. } => {
            let ms = u64::from((*steps).clamp(1, 200)) * 12 + 20_000;
            Duration::from_millis(ms)
        }
        Request::Type { text, delay_ms } => {
            let step = u64::from(delay_ms.unwrap_or(12).max(4));
            let chars = text.chars().count() as u64;
            let ms = chars.saturating_mul(step).saturating_mul(2).min(120_000) + 20_000;
            Duration::from_millis(ms)
        }
        _ => Duration::from_secs(20),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestCancelled;

impl std::fmt::Display for RequestCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request cancelled")
    }
}

impl std::error::Error for RequestCancelled {}

pub fn connect_unix_until(path: &Path, deadline: Instant) -> Result<UnixStream> {
    connect_unix_cancellable(path, deadline, &|| false)
}

pub fn connect_unix_cancellable(
    path: &Path,
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<UnixStream> {
    use rustix::net::{connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

    let addr =
        SocketAddrUnix::new(path).with_context(|| format!("invalid socket path {}", path.display()))?;
    loop {
        if is_cancelled() {
            return Err(RequestCancelled.into());
        }
        if Instant::now() >= deadline {
            bail!("connect to socket at {} timed out", path.display());
        }
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )
        .context("create unix socket")?;
        match connect(&fd, &addr) {
            Ok(()) => {
                let stream = UnixStream::from(fd);
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INPROGRESS | rustix::io::Errno::INTR) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    bail!("connect to socket at {} timed out", path.display());
                }
                std::thread::sleep(left.min(Duration::from_millis(10)));
            }
            Err(e) => {
                return Err(std::io::Error::from(e))
                    .with_context(|| format!("connect to socket at {}", path.display()));
            }
        }
    }
}

fn connect_cancellable(path: &Path, deadline: Instant, cancel: &CancelHandle) -> Result<UnixStream> {
    connect_unix_cancellable(path, deadline, &|| cancel.is_cancelled())
}

pub fn call_stream_cancellable(
    stream: UnixStream,
    req: &Request,
    timeout: Duration,
    cancel: &CancelHandle,
) -> Result<Reply> {
    let _reserve = match cancel.reserve() {
        Ok(r) => r,
        Err(e) => {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(e);
        }
    };
    call_stream_until_reserved(stream, req, Instant::now() + timeout, cancel)
}

fn call_stream_until_reserved(
    mut stream: UnixStream,
    req: &Request,
    deadline: Instant,
    cancel: &CancelHandle,
) -> Result<Reply> {
    match req {
        Request::ActivityWatch => bail!("use Client::activity_watch for a dedicated connection"),
        Request::Stream { .. } => bail!("use Client::stream for a dedicated connection"),
        _ => {}
    }
    let _guard = cancel.attach_stream(&stream)?;
    let json = serde_json::to_vec(req)?;
    let len = u32::try_from(json.len()).context("frame too large")?;
    let mut frame = Vec::with_capacity(4 + json.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&json);

    let mut written = 0usize;
    while written < frame.len() {
        if cancel.is_cancelled() {
            let _ = stream.shutdown(Shutdown::Both);
            bail!("request cancelled");
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let _ = stream.shutdown(Shutdown::Both);
            bail!("request timed out");
        }
        stream.set_write_timeout(Some(left.min(Duration::from_millis(25))))?;
        match stream.write(&frame[written..]) {
            Ok(0) => {
                if cancel.is_cancelled() {
                    bail!("request cancelled");
                }
                bail!("write frame: connection closed");
            }
            Ok(n) => written += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) if cancel.is_cancelled() => {
                let _ = stream.shutdown(Shutdown::Both);
                bail!("request cancelled: {e}");
            }
            Err(e) => return Err(e).context("write request frame"),
        }
    }

    struct CancelReader<'a> {
        stream: UnixStream,
        deadline: Instant,
        cancel: &'a CancelHandle,
    }

    impl Read for CancelReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                if self.cancel.is_cancelled() {
                    let _ = self.stream.shutdown(Shutdown::Both);
                    return Err(io::Error::other("request cancelled"));
                }
                let left = self.deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    let _ = self.stream.shutdown(Shutdown::Both);
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "request timed out"));
                }
                self.stream.set_read_timeout(Some(left.min(Duration::from_millis(25))))?;
                match self.stream.read(buf) {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(e) if self.cancel.is_cancelled() => {
                        let _ = self.stream.shutdown(Shutdown::Both);
                        return Err(io::Error::other(format!("request cancelled ({e})")));
                    }
                    Ok(0) if self.cancel.is_cancelled() => {
                        return Err(io::Error::other("request cancelled"));
                    }
                    other => return other,
                }
            }
        }
    }

    let mut reader = CancelReader { stream, deadline, cancel };
    read_reply_until(&mut reader, deadline, cancel)
}

fn read_reply_until<R: Read>(reader: &mut R, deadline: Instant, cancel: &CancelHandle) -> Result<Reply> {
    let header_bytes = match read_json_frame(reader) {
        Ok(b) => b,
        Err(e) if cancel.is_cancelled() => bail!("request cancelled: {e:#}"),
        Err(e) => return Err(e),
    };
    let header: Header = serde_json::from_slice(&header_bytes).context("decode reply header")?;
    let mut payload = Vec::new();
    if header.bytes > 0 {
        if header.bytes > MAX_FRAME as u64 {
            bail!("payload of {} bytes exceeds limit", header.bytes);
        }
        payload.resize(header.bytes as usize, 0);
        if let Err(e) = reader.read_exact(&mut payload).context("read reply payload") {
            if cancel.is_cancelled() {
                bail!("request cancelled: {e:#}");
            }
            return Err(e);
        }
    }
    if cancel.is_cancelled() {
        bail!("request cancelled");
    }
    if Instant::now() > deadline {
        bail!("request timed out");
    }
    Reply { header, payload }.into_result()
}

#[derive(Default)]
struct ClientControl {
    closed: AtomicBool,
    next_id: AtomicU64,
    active: Mutex<Vec<(u64, CancelHandle)>>,
}

impl ClientControl {
    fn register(&self, handle: &CancelHandle) -> Result<u64> {
        let mut active = self.active.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            handle.cancel();
            bail!("client shut down");
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        active.push((id, handle.clone()));
        Ok(id)
    }

    fn unregister(&self, id: u64) {
        let mut active = self.active.lock().unwrap();
        active.retain(|(entry_id, _)| *entry_id != id);
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        let handles = std::mem::take(&mut *self.active.lock().unwrap());
        for (_, h) in handles {
            h.cancel();
        }
    }
}

#[derive(Clone)]
pub struct Client {
    socket: std::path::PathBuf,
    timeout: Duration,
    custom_timeout: bool,
    control: Arc<ClientControl>,
    expected_socket: Option<Arc<std::fs::File>>,
}

fn verify_expected_socket(path: &Path, pin: &std::fs::File) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let want = pin.metadata().context("stat pinned cuad socket")?;
    anyhow::ensure!(want.file_type().is_socket(), "pinned cuad endpoint is not a Unix socket");
    let cur = std::fs::metadata(path).with_context(|| format!("connect to cuad at {}", path.display()))?;
    anyhow::ensure!(
        cur.file_type().is_socket() && (cur.dev(), cur.ino()) == (want.dev(), want.ino()),
        "cuad socket at {} was replaced",
        path.display()
    );
    Ok(())
}

impl Client {
    pub fn new(socket: impl AsRef<Path>) -> Self {
        Self {
            socket: socket.as_ref().to_path_buf(),
            timeout: Duration::from_secs(20),
            custom_timeout: false,
            control: Arc::default(),
            expected_socket: None,
        }
    }

    pub fn from_env() -> Self {
        let path = std::env::var("KMSCUA_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET.to_string());
        Self::new(path)
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    pub fn with_timeout(&self, timeout: Duration) -> Self {
        Self {
            socket: self.socket.clone(),
            timeout,
            custom_timeout: true,
            control: self.control.clone(),
            expected_socket: self.expected_socket.clone(),
        }
    }

    pub fn with_expected_socket(&self, pin: Arc<std::fs::File>) -> Self {
        Self {
            socket: self.socket.clone(),
            timeout: self.timeout,
            custom_timeout: self.custom_timeout,
            control: self.control.clone(),
            expected_socket: Some(pin),
        }
    }

    pub fn shutdown(&self) {
        self.control.shutdown();
    }

    fn effective_timeout(&self, req: &Request) -> Duration {
        if self.custom_timeout {
            self.timeout
        } else {
            self.timeout.max(request_timeout(req))
        }
    }

    pub fn call(&self, req: &Request) -> Result<Reply> {
        let cancel = CancelHandle::new();
        self.call_cancellable_timeout(req, self.effective_timeout(req), &cancel)
    }

    pub fn call_cancellable(&self, req: &Request, cancel: &CancelHandle) -> Result<Reply> {
        let timeout = self.effective_timeout(req);
        self.call_cancellable_timeout(req, timeout, cancel)
    }

    pub fn call_cancellable_timeout(
        &self,
        req: &Request,
        timeout: Duration,
        cancel: &CancelHandle,
    ) -> Result<Reply> {
        match req {
            Request::ActivityWatch => {
                bail!("use Client::activity_watch for a dedicated connection")
            }
            Request::Stream { .. } => bail!("use Client::stream for a dedicated connection"),
            _ => {}
        }
        // Reserve the CancelHandle exclusively BEFORE registering in ClientControl,
        // so a rejected overlapping call never removes the active call's shutdown hook.
        let _reserve = cancel.reserve()?;
        let call_id = self.control.register(cancel)?;
        struct Unreg<'a>(&'a ClientControl, u64);
        impl Drop for Unreg<'_> {
            fn drop(&mut self) {
                self.0.unregister(self.1);
            }
        }
        let _unreg = Unreg(&self.control, call_id);
        let deadline = Instant::now() + timeout;
        if let Some(pin) = &self.expected_socket {
            verify_expected_socket(&self.socket, pin)?;
        }
        let stream = connect_cancellable(&self.socket, deadline, cancel)?;
        if let Some(pin) = &self.expected_socket {
            if let Err(e) = verify_expected_socket(&self.socket, pin) {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(e);
            }
        }
        call_stream_until_reserved(stream, req, deadline, cancel)
    }

    pub fn stream(&self, fps: u8) -> Result<stream::Stream> {
        stream::Stream::start(self.connect()?, fps)
    }

    pub fn status(&self) -> Result<Status> {
        self.call(&Request::Status)?.data()
    }

    pub fn activity_watch(&self) -> Result<UnixStream> {
        let (stream, reply) = self.request(&Request::ActivityWatch)?;
        if reply.payload != [0] {
            bail!("invalid activity watch handshake");
        }
        stream.set_read_timeout(None)?;
        Ok(stream)
    }

    fn connect(&self) -> Result<UnixStream> {
        if let Some(pin) = &self.expected_socket {
            verify_expected_socket(&self.socket, pin)?;
        }
        let stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("connect to cuad at {}", self.socket.display()))?;
        if let Some(pin) = &self.expected_socket {
            if let Err(e) = verify_expected_socket(&self.socket, pin) {
                let _ = stream.shutdown(Shutdown::Both);
                return Err(e);
            }
        }
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        Ok(stream)
    }

    fn request(&self, req: &Request) -> Result<(UnixStream, Reply)> {
        let mut stream = self.connect()?;
        let json = serde_json::to_vec(req)?;
        write_frame(&mut stream, &json, &[])?;
        let header_bytes = read_json_frame(&mut stream)?;
        let header: Header = serde_json::from_slice(&header_bytes).context("decode reply header")?;
        let mut payload = Vec::new();
        if header.bytes > 0 {
            if header.bytes > MAX_FRAME as u64 {
                bail!("payload of {} bytes exceeds limit", header.bytes);
            }
            payload.resize(header.bytes as usize, 0);
            stream.read_exact(&mut payload).context("read reply payload")?;
        }
        Ok((stream, Reply { header, payload }.into_result()?))
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;

    #[test]
    fn action_aware_timeouts_allow_valid_pen_strokes_holds_drags_and_typing() {
        let points = vec![
            PenPoint { x: 0, y: 0, pressure: 0.5, tilt_x: 0, tilt_y: 0 },
            PenPoint { x: 100, y: 50, pressure: 0.8, tilt_x: 0, tilt_y: 0 },
        ];
        validate_stroke(&points, Some(10.0)).unwrap();
        let stroke = Request::PenStroke {
            points,
            smooth: true,
            duration: Some(10.0),
            eraser: false,
            modifiers: vec![],
        };
        assert!(request_timeout(&stroke) >= Duration::from_secs(30));
        assert!(
            request_timeout(&Request::Guarded { layout_rev: 1, action: Box::new(stroke) })
                >= Duration::from_secs(30)
        );
        let drag = Request::Drag {
            from_x: 0,
            from_y: 0,
            to_x: 100,
            to_y: 100,
            button: Button::Left,
            steps: 200,
            modifiers: vec![],
        };
        assert!(
            request_timeout(&Request::Guarded { layout_rev: 1, action: Box::new(drag) })
                >= Duration::from_millis(22_400)
        );
        let hold = Request::KeyHold { keys: vec!["a".into()], seconds: 100.0 };
        assert!(request_timeout(&hold) >= Duration::from_secs(120));
        let long_type = Request::Type { text: "a".repeat(1000), delay_ms: None };
        assert!(request_timeout(&long_type) >= Duration::from_secs(44));
        assert_eq!(request_timeout(&Request::Ping), Duration::from_secs(20));

        // Client::call uses action-aware timeout by default, but honors explicit with_timeout.
        let default_client = Client::new("/nonexistent");
        assert!(default_client.effective_timeout(&long_type) >= Duration::from_secs(44));
        let short_client = default_client.with_timeout(Duration::from_secs(3));
        assert_eq!(short_client.effective_timeout(&long_type), Duration::from_secs(3));
    }

    #[test]
    fn cancel_handle_rejects_overlapping_attachment_and_preserves_active_shutdown_hook() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cuad.sock");
        let listener = Listener::bind(&path, 0o600)?;
        let client = Client::new(&path);
        let client_a = client.clone();
        let client_b = client.clone();
        let shared = CancelHandle::new();
        let shared_a = shared.clone();
        let shared_b = shared.clone();
        let (received_tx, received_rx) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            let server = scope.spawn(move || {
                let (mut s, _) = listener.socket.accept().unwrap();
                let _ = read_json_frame(&mut s).unwrap();
                received_tx.send(()).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                let mut b = [0u8; 1];
                match s.read(&mut b) {
                    Ok(0) => true,
                    Err(e)
                        if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe) =>
                    {
                        true
                    }
                    _ => false,
                }
            });
            let worker_a = scope.spawn(move || {
                client_a
                    .call_cancellable(&Request::KeyHold { keys: vec!["a".into()], seconds: 30.0 }, &shared_a)
            });
            received_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            // Overlapping Call B sharing the same CancelHandle must be rejected without
            // unregistering Call A from ClientControl.
            let err_b = client_b.call_cancellable(&Request::Ping, &shared_b).unwrap_err();
            assert!(format!("{err_b:#}").contains("already attached"), "{err_b:#}");

            // Now client.shutdown() MUST still close Call A promptly via EOF/reset!
            let t0 = Instant::now();
            client.shutdown();
            let err_a = worker_a.join().unwrap().unwrap_err();
            assert!(format!("{err_a:#}").contains("cancelled"), "{err_a:#}");
            assert!(server.join().unwrap(), "server must see clean EOF/reset, not timeout");
            assert!(t0.elapsed() < Duration::from_millis(500));
            shared.cancel();
            assert!(shared.is_cancelled());
            assert!(client.call(&Request::Ping).is_err());
        });
        Ok(())
    }

    #[test]
    fn explicit_short_timeout_is_bounded_without_overshooting() -> Result<()> {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let cancel = CancelHandle::new();
        let t0 = Instant::now();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                call_stream_cancellable(client_sock, &Request::Ping, Duration::from_millis(60), &cancel)
            });
            let _ = read_json_frame(&mut server_sock).unwrap();
            let err = worker.join().unwrap().unwrap_err();
            assert!(format!("{err:#}").contains("timed out"), "{err:#}");
            assert!(t0.elapsed() < Duration::from_millis(250));
        });

        // A complete reply whose final payload byte arrives just after the deadline
        // must still fail with a timeout rather than returning late success.
        struct LateFinalByteReader {
            data: Vec<u8>,
            pos: usize,
            deadline: Instant,
        }
        impl Read for LateFinalByteReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let remaining = self.data.len() - self.pos;
                if remaining > 1 {
                    let n = buf.len().min(remaining - 1);
                    buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                    self.pos += n;
                    return Ok(n);
                }
                while Instant::now() <= self.deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                buf[0] = self.data[self.pos];
                self.pos += 1;
                Ok(1)
            }
        }
        let header = Header { ok: true, error: None, data: serde_json::json!({"pong": true}), bytes: 4 };
        let header_json = serde_json::to_vec(&header)?;
        let mut wire = Vec::new();
        wire.extend_from_slice(&(header_json.len() as u32).to_le_bytes());
        wire.extend_from_slice(&header_json);
        wire.extend_from_slice(b"ABCD");
        let deadline = Instant::now() + Duration::from_millis(15);
        let mut late_reader = LateFinalByteReader { data: wire, pos: 0, deadline };
        let cancel2 = CancelHandle::new();
        let err = read_reply_until(&mut late_reader, deadline, &cancel2).unwrap_err();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        Ok(())
    }

    #[test]
    fn cancel_handle_shuts_down_active_stream_during_partial_reply() -> Result<()> {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let cancel = CancelHandle::new();
        let trigger = cancel.clone();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                call_stream_cancellable(
                    client_sock,
                    &Request::Guarded {
                        layout_rev: 7,
                        action: Box::new(Request::PointerMove { x: 10, y: 20 }),
                    },
                    Duration::from_secs(5),
                    &cancel,
                )
            });
            let req: Request = serde_json::from_slice(&read_json_frame(&mut server_sock)?)?;
            assert!(matches!(req, Request::Guarded { layout_rev: 7, .. }));
            server_sock.write_all(&[16, 0, 0, 0, b'{'])?;
            trigger.cancel();
            let err = worker.join().unwrap().unwrap_err();
            assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
            server_sock.set_read_timeout(Some(Duration::from_secs(2)))?;
            match server_sock.read(&mut [0]) {
                Ok(n) => assert_eq!(n, 0),
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::ConnectionReset),
            }
            Ok(())
        })
    }

    #[test]
    fn pre_cancelled_handle_never_writes_request() -> Result<()> {
        let (client_sock, mut server_sock) = UnixStream::pair()?;
        let cancel = CancelHandle::new();
        cancel.cancel();
        let err = call_stream_cancellable(client_sock, &Request::Ping, Duration::from_secs(1), &cancel)
            .unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"));
        server_sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        assert_eq!(server_sock.read(&mut [0])?, 0);
        Ok(())
    }
}
