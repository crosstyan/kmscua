//! Wire protocol between `cua` (unprivileged, in the user session) and `cuad`
//! (root, owns the DRM scanout and the uinput devices).
//!
//! Framing, both directions: `u32` little-endian length, then that many bytes
//! of JSON. A response may carry a binary payload after its JSON header; the
//! header's `bytes` field says how many bytes follow.
//!
//! Every coordinate in this protocol is a desktop pixel: the same space the
//! screenshot is in. With one display, desktop pixels are its scanout pixels.
//! With several, the daemon places each display's scanout in one desktop
//! space ([`DisplayInfo::desktop`]) using the layout `SetLayout` pushes to it;
//! the primary display stays 1:1 and the others are resampled by their own
//! factor. There is no logical/physical scale anywhere else.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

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

/// One sample of a stylus stroke: desktop pixel, pressure 0..1, tilt -64..63.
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

/// Bound daemon work per gesture, including requests sent directly over the socket.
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
    /// Daemon status: backend, displays, uinput devices, uptime.
    Status,
    Displays,
    /// Upgrade the connection to a cursorless primary-output DMA-BUF stream.
    /// Use kmscua_stream::Stream for the handshake and subsequent FD transfer.
    Stream { fps: u8 },
    /// Watch seat0 once on a dedicated connection. A normal success header
    /// with payload [0] means armed. One raw byte [1] means activity.
    /// Any error or EOF also requires the controller to stop. Reconnect
    /// to re-arm. No raw input events cross the socket.
    ActivityWatch,
    /// Perform one complete input gesture only if the display layout still
    /// matches the screenshot. Older daemons reject this entire request.
    Guarded { layout_rev: u64, action: Box<Request> },
    /// One frame of the scanout with the hardware cursor composited in.
    Screenshot {
        /// Upper bound on the longest side of the returned image. The
        /// daemon downscales by an integer factor, so 3840 -> 1920 for 1920
        /// and 3840 -> 1280 for 1568. None = native.
        #[serde(default)]
        max_side: Option<u32>,
        #[serde(default)]
        format: ImageFormat,
        /// JPEG quality 1-100 (ignored for PNG).
        #[serde(default)]
        quality: Option<u8>,
        /// Composite the cursor (default true).
        #[serde(default)]
        cursor: Option<bool>,
        /// Crop to this desktop rect before resizing.
        #[serde(default)]
        region: Option<Rect>,
    },
    /// Where the hardware cursor is right now, in desktop pixels.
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
        /// Key names held for the duration of the click, e.g. ["ctrl","shift"].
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
        /// Intermediate motion events between the endpoints.
        #[serde(default = "drag_steps")]
        steps: u32,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    /// Stylus tap: hover, touch down at `pressure` (0..1), lift.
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
    /// Stylus stroke through `points`, interpolating pressure and tilt.
    PenStroke {
        points: Vec<PenPoint>,
        /// Curve through the points instead of joining them with straight lines.
        #[serde(default)]
        smooth: bool,
        /// Travel time in seconds. By default, pace by path length.
        #[serde(default)]
        duration: Option<f32>,
        #[serde(default)]
        eraser: bool,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    /// Wheel detents. `dy > 0` scrolls down, `dx > 0` scrolls right.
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
    /// Raw evdev key code (`KEY_*` from linux/input-event-codes.h).
    Key {
        code: u16,
        down: bool,
    },
    /// Chord by name: `["ctrl", "shift", "t"]`. Pressed in order, released in
    /// reverse, always fully released before the reply.
    KeyCombo {
        keys: Vec<String>,
    },
    /// Hold a chord down for `seconds` (max 100), then release it.
    KeyHold {
        keys: Vec<String>,
        seconds: f32,
    },
    /// Type text through the virtual keyboard. ASCII only in this version;
    /// callers paste anything else through the clipboard.
    Type {
        text: String,
        /// Delay between key events in milliseconds.
        #[serde(default)]
        delay_ms: Option<u32>,
    },
    /// Nudge the pointer by one pixel and back, to wake a blanked output.
    Wake,
    /// Start recording the scanout to an MP4 in the daemon's recording dir.
    RecordStart {
        /// Base name without extension; default is a timestamp.
        #[serde(default)]
        name: Option<String>,
        /// Frames per second, default 15.
        #[serde(default)]
        fps: Option<u32>,
        /// Longest side of the encoded video, default 1920 (integer box
        /// downscale of the scanout, so 3840 -> 1920).
        #[serde(default)]
        max_side: Option<u32>,
        /// Video bitrate in kbit/s, default 6000.
        #[serde(default)]
        bitrate_kbps: Option<u32>,
        /// Stop automatically after this many seconds, default 600.
        #[serde(default)]
        max_seconds: Option<u32>,
        /// Composite the cursor, default true.
        #[serde(default)]
        cursor: Option<bool>,
    },
    /// Stop the recording and finalize the file.
    RecordStop,
    RecordStatus,
    /// Tell the daemon how the compositor arranges the displays. DRM only
    /// knows each CRTC's mode; where a monitor sits next to another, and at
    /// what scale, lives in the compositor. `cua layout` reads it there and
    /// pushes it here. An empty list resets to the single-display default.
    SetLayout {
        monitors: Vec<LayoutMonitor>,
    },
}

/// One monitor of the compositor's layout, as a rectangle in the
/// compositor's logical space. Only the rectangles' proportions and
/// positions relative to each other matter: the daemon rescales the whole
/// layout so the primary display is 1:1 with its scanout, so the same
/// numbers work whether they come from Mutter (logical pixels) or from
/// xrandr under Xwayland (a uniform multiple of them).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LayoutMonitor {
    /// Connector name as the compositor spells it ("HDMI-1", "DP-2"); the
    /// daemon normalizes it against the kernel's spelling ("HDMI-A-1").
    pub connector: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordInfo {
    pub recording: bool,
    pub path: Option<String>,
    pub codec: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub frames: u64,
    pub dropped: u64,
    pub seconds: f32,
    /// Set once stopped: whether the encoder exited cleanly and the file is playable.
    pub finalized: Option<bool>,
    pub error: Option<String>,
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
    /// CRTC offset into its framebuffer. Compositors give every CRTC its own
    /// framebuffer, so this is 0 and says nothing about the desktop layout;
    /// `desktop` does.
    pub x: u32,
    pub y: u32,
    /// Current mode, in scanout pixels.
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub active: bool,
    /// Where this display sits in desktop space (the space screenshots and
    /// input coordinates are in). None: not placed, so not captured and not
    /// reachable by the pointer, until a layout places it.
    #[serde(default)]
    pub desktop: Option<Rect>,
    /// Scanout pixels per desktop pixel: 1.0 for the primary display, the
    /// ratio of the two displays' pixel densities for the others.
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

/// Header of a screenshot reply; the encoded image follows as the payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotInfo {
    /// Size of the returned image.
    pub width: u32,
    pub height: u32,
    /// Size of the desktop region the image was taken from. Multiply an image
    /// coordinate by `scale` to get a desktop coordinate.
    pub source_width: u32,
    pub source_height: u32,
    pub scale: f32,
    /// Desktop offset of the region (the desktop rect's origin for a
    /// full-screen shot).
    pub origin_x: i32,
    pub origin_y: i32,
    pub mime: String,
    pub cursor: Option<CursorInfo>,
    pub grab_ms: f32,
    pub encode_ms: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    /// Generation of the KMS desktop mapping. Zero if unknown or frozen for recording.
    #[serde(default)]
    pub layout_rev: u64,
    pub version: String,
    /// `<git hash>[-dirty]` of the daemon's build; `cua doctor` compares it
    /// with its own to catch a daemon that was not restarted after an
    /// install. Empty from daemons older than this field.
    #[serde(default)]
    pub build_id: String,
    /// The long build description, as `cuad --version` prints it.
    #[serde(default)]
    pub build: String,
    pub uptime_s: u64,
    pub gpu_driver: Option<String>,
    pub displays: Vec<DisplayInfo>,
    /// Union rect of the placed displays in desktop space; the uinput ABS range.
    pub desktop: Rect,
    /// Where the layout came from: "compositor" after `SetLayout`, None for
    /// the single-display default (only the primary CRTC is placed).
    #[serde(default)]
    pub layout: Option<String>,
    pub pointer_device: String,
    pub keyboard_device: String,
    /// Stylus/tablet device name, empty on backends without one.
    #[serde(default)]
    pub pen_device: String,
    pub cursor_supported: bool,
    pub requests_served: u64,
    /// Encoder the recorder will use, None when recording is disabled or no
    /// GStreamer encoder was found.
    pub record_codec: Option<String>,
    pub record_dir: Option<String>,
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

/// A reply from the daemon: decoded header plus the raw payload (if any).
#[derive(Debug)]
pub struct Reply {
    pub header: Header,
    pub payload: Vec<u8>,
}

impl Reply {
    pub fn into_result(self) -> Result<Reply> {
        if self.header.ok {
            Ok(self)
        } else {
            bail!(
                "{}",
                self.header
                    .error
                    .unwrap_or_else(|| "daemon returned an error without a message".into())
            )
        }
    }

    pub fn data<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_value(self.header.data.clone()).context("decode reply data")
    }
}

/// Blocking client. One connection per request keeps the daemon stateless
/// per peer and lets it enforce per-request atomicity.
pub struct Client {
    socket: std::path::PathBuf,
    timeout: Duration,
}

impl Clone for Client {
    fn clone(&self) -> Self {
        Self { socket: self.socket.clone(), timeout: self.timeout }
    }
}

impl Client {
    pub fn new(socket: impl AsRef<Path>) -> Self {
        Self {
            socket: socket.as_ref().to_path_buf(),
            timeout: Duration::from_secs(20),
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
        Self { socket: self.socket.clone(), timeout }
    }

    pub fn call(&self, req: &Request) -> Result<Reply> {
        if matches!(req, Request::ActivityWatch) {
            bail!("use Client::activity_watch for a dedicated connection");
        }
        self.request(req).map(|(_, reply)| reply)
    }

    /// Arm a one-shot watch. Keep the returned socket open and stop automation
    /// on any byte, EOF or read error. Close it to stop watching.
    pub fn activity_watch(&self) -> Result<UnixStream> {
        let (stream, reply) = self.request(&Request::ActivityWatch)?;
        if reply.payload != [0] {
            bail!("invalid activity watch handshake");
        }
        stream.set_read_timeout(None)?;
        Ok(stream)
    }

    fn request(&self, req: &Request) -> Result<(UnixStream, Reply)> {
        let mut stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("connect to cuad at {}", self.socket.display()))?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let json = serde_json::to_vec(req)?;
        write_frame(&mut stream, &json, &[])?;
        let header_bytes = read_json_frame(&mut stream)?;
        let header: Header = serde_json::from_slice(&header_bytes).context("decode reply header")?;
        let mut payload = Vec::new();
        if header.bytes > 0 {
            if header.bytes as usize > MAX_FRAME {
                bail!("payload of {} bytes exceeds limit", header.bytes);
            }
            payload.resize(header.bytes as usize, 0);
            stream.read_exact(&mut payload).context("read reply payload")?;
        }
        Ok((stream, Reply { header, payload }.into_result()?))
    }
}
