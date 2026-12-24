use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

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
    Stream { fps: u8 },
    ActivityWatch,
    Guarded { layout_rev: u64, action: Box<Request> },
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub layout_rev: u64,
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
        Self {
            header: Header { ok: true, error: None, data, bytes: payload.len() as u64 },
            payload,
        }
    }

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

#[derive(Clone)]
pub struct Client {
    socket: std::path::PathBuf,
    timeout: Duration,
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
        match req {
            Request::ActivityWatch => bail!("use Client::activity_watch for a dedicated connection"),
            Request::Stream { .. } => bail!("use Client::stream for a dedicated connection"),
            _ => {}
        }
        self.request(req).map(|(_, reply)| reply)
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
        let stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("connect to cuad at {}", self.socket.display()))?;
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
