//! The direct transport gets only the selected, downscaled picture. Its
//! stdout requests frames and can return a final plain-text label. No remote input.
use anyhow::{ensure, Context, Result};
use image::{Rgba, RgbaImage};
use kmscua_proto::Client;
use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
};

#[derive(clap::Args, Debug)]
pub(crate) struct Options {
    /// Share the primary output by connector name. Requires a DMA-BUF grant.
    #[arg(
        long,
        required_unless_present = "synthetic",
        conflicts_with = "synthetic"
    )]
    display: Option<String>,
    /// Generate a moving shape without opening the desktop or daemon.
    #[arg(long)]
    synthetic: bool,
    /// Contact Skydive using the Codex ChatGPT sign-in. Shares video and consumes usage.
    #[arg(long)]
    connect: bool,
    /// Use the optional cua-pion WebRTC peer for video and events.
    #[arg(long)]
    pion: bool,
    /// Declare macOS in the hosted computer protocol. Local input stays disabled.
    #[arg(long, requires = "connect")]
    macos_compat: bool,
    /// Tell Skydive this display uses GNOME on Linux, including the Super shortcut.
    #[arg(long, requires_all = ["connect", "display"])]
    gnome: bool,
    /// Show the last label as a native notification after capture ends.
    #[arg(long)]
    notify: bool,
    /// Maximum video frame rate.
    #[arg(long,default_value_t=12,value_parser=clap::value_parser!(u8).range(1..=30))]
    fps: u8,
    /// End the preview after this many seconds of connected time.
    #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u16).range(1..=300))]
    seconds: u16,
    /// Text instruction. No microphone or input injection.
    prompt: String,
}

struct Panel(u32);
impl Panel {
    fn next(&mut self) -> RgbaImage {
        let mut pixels = RgbaImage::from_pixel(640, 360, Rgba([240, 244, 250, 255]));
        let left = 60 + (self.0 * 8) % 400;
        for y in 120..240 {
            for x in left..left + 120 {
                pixels.put_pixel(x, y, Rgba([28, 80, 220, 255]));
            }
        }
        self.0 += 1;
        pixels
    }
}

#[cfg(feature = "live-stream")]
struct Display {
    session: String,
    revision: u64,
    region: kmscua_proto::Rect,
    stream: Option<kmscua_stream::Stream>,
}

#[cfg(feature = "live-stream")]
impl Display {
    fn next(&mut self, client: &Client, fps: u8, size: (u32, u32)) -> Result<RgbaImage> {
        ensure!(
            super::seat::active()? == self.session,
            "active session changed"
        );
        if self.stream.is_none() {
            self.stream = Some(kmscua_stream::Stream::open(client.socket_path(), fps)?);
        }
        let (header, rgba) = self.stream.as_mut().unwrap().next_frame()?;
        ensure!(
            header.layout_rev == self.revision
                && header.region == self.region
                && rgba.dimensions() == (self.region.width, self.region.height),
            "selected display must match the unchanged primary scanout"
        );
        let scaled =
            image::imageops::resize(&rgba, size.0, size.1, image::imageops::FilterType::Nearest);
        ensure!(
            super::seat::active()? == self.session,
            "active session changed"
        );
        Ok(scaled)
    }
}

// Fit the negotiated H.264 Baseline level, including macroblock padding.
#[cfg(any(feature = "live-stream", test))]
fn video_size(w: u32, h: u32) -> Result<(u32, u32)> {
    ensure!(w > 0 && h > 0, "empty display");
    let mut side = w.max(h).min(1280);
    loop {
        let scale = |n: u32| ((u64::from(n) * u64::from(side) / u64::from(w.max(h))) as u32) & !1;
        let (width, height) = (scale(w), scale(h));
        ensure!(
            width >= 16 && height >= 16,
            "unsupported display aspect ratio"
        );
        if width.div_ceil(16) * height.div_ceil(16) <= 3600 {
            return Ok((width, height));
        }
        side -= 2;
    }
}

struct Transport(Child);
impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) fn run(client: &Client, opts: &Options) -> Result<()> {
    ensure!(
        !opts.prompt.trim().is_empty() && opts.prompt.len() <= 16384,
        "expected 1–16384 bytes of text"
    );
    if opts.synthetic {
        let mut panel = Panel(0);
        return serve(opts, (640, 360), || Ok(panel.next()));
    }
    #[cfg(feature = "live-stream")]
    {
        let name = opts.display.as_deref().context("select a display")?;
        let (session, revision, region) = super::frame::select_display(client, name, false)?;
        let size = video_size(region.width, region.height)?;
        let mut display = Display {
            session,
            revision,
            region,
            stream: None,
        };
        serve(opts, size, || display.next(client, opts.fps, size))
    }
    #[cfg(not(feature = "live-stream"))]
    {
        let _ = client;
        anyhow::bail!("desktop video requires the cua/live-stream feature")
    }
}

fn serve(
    opts: &Options,
    size: (u32, u32),
    mut next: impl FnMut() -> Result<RgbaImage>,
) -> Result<()> {
    let path = std::env::current_exe()?.with_file_name("cua-skydive");
    let mut command = Command::new(&path);
    command
        .env_clear()
        .args([
            "--width",
            &size.0.to_string(),
            "--height",
            &size.1.to_string(),
            "--fps",
            &opts.fps.to_string(),
            "--seconds",
            &opts.seconds.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if opts.gnome {
        command.arg("--gnome");
    }
    if opts.notify {
        command.arg("--return-label");
    }
    if opts.pion {
        command.arg("--pion-preview");
    }
    if opts.macos_compat {
        command.arg("--macos-compat");
    }
    if opts.connect {
        command.arg("--connect");
        for name in [
            "HOME",
            "CODEX_HOME",
            "KMSCUA_SKYDIVE_PROXY",
            "KMSCUA_SKYDIVE_STUN",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
    }
    let mut transport = Transport(command.spawn().with_context(|| {
        format!(
            "start {} (build skydive/ and install beside cua)",
            path.display()
        )
    })?);
    let mut input = transport.0.stdin.take().context("missing transport pipe")?;
    let mut output = transport.0.stdout.take().context("missing credit pipe")?;
    input.write_all(&(opts.prompt.len() as u32).to_le_bytes())?;
    input.write_all(opts.prompt.as_bytes())?;
    let mut credit = [0];
    let mut label = None;
    while output.read(&mut credit)? != 0 {
        if credit == *b"L" && opts.notify {
            let mut len = [0; 4];
            output.read_exact(&mut len)?;
            let size = u32::from_le_bytes(len) as usize;
            ensure!((1..=4096).contains(&size), "invalid label length");
            let mut text = vec![0; size];
            output.read_exact(&mut text)?;
            label = Some(String::from_utf8(text)?);
            break;
        }
        ensure!(credit == *b"F", "unknown transport request");
        let image = next()?;
        ensure!(image.dimensions() == size, "video dimensions changed");
        input.write_all(image.as_raw())?;
    }
    drop(input);
    ensure!(transport.0.wait()?.success(), "Skydive preview failed");
    if let Some(text) = label {
        let safe = notification_body(&text);
        if !safe.is_empty() {
            let status = Command::new("notify-send")
                .args(["--app-name=kmscua", "--transient", "--", "Skydive", &safe])
                .status()
                .context("send desktop notification with notify-send")?;
            ensure!(status.success(), "desktop notification failed");
        }
    }
    Ok(())
}

// Notification daemons may interpret a subset of Pango markup.
fn notification_body(text: &str) -> String {
    let plain: String = text.chars().filter(|c| !c.is_control()).take(512).collect();
    plain
        .trim()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_one_source_and_never_accepts_execution() {
        use clap::Parser;
        let parse = |flags: &[&str]| {
            crate::Args::try_parse_from(
                ["cua", "skydive", "test"]
                    .into_iter()
                    .chain(flags.iter().copied()),
            )
        };
        assert!(parse(&[]).is_err());
        assert!(parse(&["--synthetic", "--display", "DP-1"]).is_err());
        assert!(parse(&["--synthetic", "--execute"]).is_err());
        assert!(parse(&["--display", "DP-1", "--fps", "31"]).is_err());
        let crate::Cmd::Skydive(opts) = parse(&["--synthetic"]).unwrap().cmd else {
            unreachable!();
        };
        assert!(!opts.connect && !opts.macos_compat && !opts.pion);
        assert!(parse(&["--synthetic", "--macos-compat"]).is_err());
        assert!(parse(&["--synthetic", "--pion", "--macos-compat", "--connect"]).is_ok());
    }

    #[test]
    fn escapes_label_markup() {
        assert_eq!(
            notification_body("<b>a & b</b>\0"),
            "&lt;b&gt;a &amp; b&lt;/b&gt;"
        );
    }

    #[test]
    fn respects_level_and_preserves_orientation() {
        assert_eq!(video_size(2560, 1440).unwrap(), (1280, 720));
        assert_eq!(video_size(1440, 2560).unwrap(), (720, 1280));
        assert_eq!(video_size(2048, 2048).unwrap(), (960, 960));
        assert!(video_size(0, 10).is_err());
    }
}
