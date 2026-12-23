//! cua: the unprivileged half of kmscua.
//!
//! A CLI for humans and scripts, and an MCP stdio server for agents. Pixels
//! and input go to cuad over its socket, or to an isolated `private-desktop`
//! Sway session via `--private`. Anything that needs the user's session
//! (keyboard layout, clipboard paste, AT-SPI) finds the session environment
//! itself, so it also works from an SSH shell.

mod live;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
#[cfg(feature = "dbus")]
use kmscua_mcp::layout;
use kmscua_mcp::{
    handedness, private_desktop::PrivateDesktop, type_text, video, Backend, ServeOptions,
};
use kmscua_proto::{
    validate_stroke, Button, Client, ImageFormat, PenPoint, RecordInfo, Rect, Request, ScreenshotInfo,
};

#[derive(Parser, Debug)]
#[command(name = "cua", version = env!("KMSCUA_BUILD"), about)]
struct Args {
    /// cuad socket (or KMSCUA_SOCKET).
    #[arg(long, conflicts_with = "private")]
    socket: Option<PathBuf>,
    /// Use a private-desktop/start session directory (or KMSCUA_PRIVATE).
    #[arg(
        long,
        global = true,
        env = "KMSCUA_PRIVATE",
        value_name = "DIR"
    )]
    private: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Ask a vision planner about one monitor, private desktop, or image. Guide only unless --execute.
    Live(live::Options),
    /// Run L1 structured predicate/choice decisions over text or a screenshot.
    Decide(live::decide::Options),
    /// Inspect configured providers, roles, endpoints, and API key status.
    Providers(live::config::ProvidersOptions),
    /// Start a Skydive WebRTC session. Loopback unless --connect.
    Skydive(live::skydive::Options),
    /// Check the daemon (or private desktop), the session, and helper tools.
    Doctor,
    /// Daemon or private desktop status JSON.
    Status,
    /// Connected displays.
    Displays,
    /// Read the monitor arrangement from the compositor (GNOME) and push it
    /// to cuad, so screenshots and input cover every monitor. The MCP
    /// server does this at start; run it by hand after rearranging monitors.
    Layout {
        /// Forget the layout: back to capturing the first display only.
        #[arg(long)]
        clear: bool,
        /// Print the layout as read from the compositor without pushing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Save a screenshot.
    Screenshot {
        #[arg(short, long, default_value = "screenshot.png")]
        out: PathBuf,
        /// Longest side in pixels (default: native).
        #[arg(long)]
        max_side: Option<u32>,
        #[arg(long)]
        jpeg: bool,
        #[arg(long)]
        no_cursor: bool,
        /// Crop: x,y,w,h in scanout pixels.
        #[arg(long, value_parser = parse_rect)]
        region: Option<Rect>,
    },
    /// Where the cursor is.
    Cursor,
    /// Move the pointer.
    Move { x: i32, y: i32 },
    /// Click at a point.
    Click {
        x: i32,
        y: i32,
        /// left|right|middle press that physical button; primary|secondary
        /// follow the desktop's left-handed setting.
        #[arg(long, default_value = "primary", value_parser = parse_button)]
        button: CliButton,
        #[arg(long, default_value_t = 1)]
        count: u32,
    },
    /// Drag from one point to another.
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        #[arg(long, default_value = "primary", value_parser = parse_button)]
        button: CliButton,
    },
    /// Tap the uinput stylus at desktop pixel X Y.
    PenClick {
        x: i32,
        y: i32,
        #[command(flatten)]
        pen: PenOptions,
    },
    /// Draw through x,y[,pressure[,tilt_x[,tilt_y]]] points. Point values override flags.
    PenStroke {
        #[arg(required = true, value_name = "POINT")]
        points: Vec<String>,
        #[command(flatten)]
        pen: PenOptions,
        /// Curve through the points. Straight segments by default.
        #[arg(long)]
        smooth: bool,
        /// Travel time in seconds (0.01 to 10). By default, pace by path length.
        #[arg(long, value_name = "SECONDS")]
        duration: Option<f32>,
    },
    /// Scroll wheel detents at a point (dy > 0 scrolls down).
    Scroll {
        x: i32,
        y: i32,
        #[arg(long, default_value_t = 0)]
        dx: i32,
        #[arg(long, default_value_t = 0)]
        dy: i32,
    },
    /// Key chord, e.g. "ctrl+shift+t" or "enter".
    Key { combo: String },
    /// Type text using the Wayland keyboard layout when available. Paste unmapped characters.
    Type { text: String },
    /// Wake a blanked display.
    Wake,
    /// Which app, window and element have focus, with the element's text (AT-SPI or Sway).
    Focused,
    /// Screen recording (H.264 MP4, hardware encoder when available).
    #[command(subcommand)]
    Record(RecordCmd),
    /// Run the MCP server on stdio.
    Mcp {
        /// Longest side of screenshots sent to the model (default 1920; Claude
        /// accepts up to 2576, 1080p is the documented cost/accuracy balance).
        #[arg(long)]
        max_side: Option<u32>,
        /// `all` (default) or `core`: only the vendor-shaped tools the model
        /// was trained on, no wait_for_*, record_* or get_focused. Use `core`
        /// in a harness that loads every tool schema into the context.
        #[arg(long, default_value = "all")]
        tools: String,
    },
}

#[derive(Subcommand, Debug)]
enum RecordCmd {
    /// Start recording.
    Start {
        /// Base name without extension (default: timestamp).
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = 15)]
        fps: u32,
        #[arg(long, default_value_t = 1920)]
        max_side: u32,
        #[arg(long, default_value_t = 600)]
        max_seconds: u32,
    },
    /// Stop and finalize; optionally copy the MP4 somewhere.
    Stop {
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    Status,
    /// Contact sheet PNG of a recording.
    Sheet {
        path: PathBuf,
        #[arg(short, long, default_value = "sheet.png")]
        out: PathBuf,
        #[arg(long, default_value_t = 6)]
        tiles: u32,
    },
    /// Extract frames: --at 1.5,3 | --every 2 | --scene 0.005 [--region x,y,w,h] [--sheet]
    Frames {
        path: PathBuf,
        #[arg(long, value_delimiter = ',')]
        at: Option<Vec<f32>>,
        #[arg(long)]
        every: Option<f32>,
        /// Fraction (0..1) of region pixels that must change between
        /// consecutive frames; every frame is compared.
        #[arg(long)]
        scene: Option<f32>,
        /// Only this screen rectangle, x,y,w,h in scanout pixels (video
        /// pixels if the recording has no manifest).
        #[arg(long)]
        region: Option<String>,
        #[arg(long, default_value_t = 8)]
        max: usize,
        #[arg(long, default_value_t = 800)]
        max_side: u32,
        /// One tiled PNG instead of one file per frame.
        #[arg(long)]
        sheet: bool,
        #[arg(long, default_value = ".")]
        out_dir: PathBuf,
    },
    /// List the runs of frames where a region changed, frame by frame.
    Changes {
        path: PathBuf,
        /// x,y,w,h in scanout pixels (video pixels without a manifest).
        #[arg(long)]
        region: Option<String>,
        /// Fraction (0..1) of region pixels that must differ from the previous frame.
        #[arg(long, default_value_t = 0.005)]
        threshold: f32,
        #[arg(long, default_value_t = 0.0)]
        from: f32,
        #[arg(long)]
        to: Option<f32>,
        #[arg(long)]
        json: bool,
    },
    /// Print the manifest written beside a recording.
    Info { path: PathBuf },
}

fn cli_crop(path: &Path, region: &Option<String>) -> Result<Option<video::Crop>> {
    let Some(r) = region else { return Ok(None) };
    let v: Vec<i32> = r
        .split(',')
        .map(|x| x.trim().parse::<i32>())
        .collect::<std::result::Result<_, _>>()
        .context("region is x,y,w,h")?;
    let [x, y, w, h] = v[..] else {
        bail!("region is x,y,w,h")
    };
    let crop = match video::read_manifest(path) {
        Ok(m) if m.scale > 0.0 => video::crop_from_scanout(&m, x, y, w, h),
        _ => {
            let (vw, vh, _) = video::probe(path)?;
            video::Crop {
                x: x.max(0) as u32,
                y: y.max(0) as u32,
                w: w.max(2) as u32,
                h: h.max(2) as u32,
            }
            .clamp_to(vw, vh)
        }
    };
    crop.map(Some)
        .ok_or_else(|| anyhow::anyhow!("region lies outside the video"))
}

/// A button as the CLI names it: a physical one, or a role the desktop's
/// handedness resolves.
#[derive(Clone, Copy, Debug)]
enum CliButton {
    Physical(Button),
    Primary,
    Secondary,
}

impl CliButton {
    fn resolve(self, backend: &dyn Backend) -> Result<Button> {
        let logical = match self {
            CliButton::Physical(b) => return Ok(b),
            CliButton::Primary => Button::Left,
            CliButton::Secondary => Button::Right,
        };
        let h = match backend.handedness() {
            Some(h) => h,
            None => tokio::runtime::Runtime::new()?.block_on(handedness::detect()),
        };
        Ok(h.physical(logical))
    }
}

fn parse_button(s: &str) -> Result<CliButton, String> {
    match s.to_ascii_lowercase().as_str() {
        "left" => Ok(CliButton::Physical(Button::Left)),
        "right" => Ok(CliButton::Physical(Button::Right)),
        "middle" => Ok(CliButton::Physical(Button::Middle)),
        "primary" => Ok(CliButton::Primary),
        "secondary" => Ok(CliButton::Secondary),
        _ => Err(format!(
            "unknown button {s}: want primary, secondary, left, right or middle"
        )),
    }
}

#[derive(clap::Args, Debug)]
struct PenOptions {
    /// Pressure from 0 to 1.
    #[arg(long, default_value_t = 0.5)]
    pressure: f32,
    /// X tilt from -64 to 63.
    #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
    tilt_x: i32,
    /// Y tilt from -64 to 63.
    #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
    tilt_y: i32,
    /// Use the eraser end.
    #[arg(long)]
    eraser: bool,
    /// Keys to hold throughout the gesture, e.g. ctrl+shift.
    #[arg(long, value_name = "CHORD")]
    modifiers: Vec<String>,
}

impl PenOptions {
    fn point(&self, x: i32, y: i32) -> Result<PenPoint> {
        let point = PenPoint { x, y, pressure: self.pressure, tilt_x: self.tilt_x, tilt_y: self.tilt_y };
        point.validate()?;
        Ok(point)
    }

    fn click(&self, x: i32, y: i32) -> Result<Request> {
        let PenPoint { x, y, pressure, tilt_x, tilt_y } = self.point(x, y)?;
        Ok(Request::PenClick {
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
            eraser: self.eraser,
            modifiers: self.modifiers.clone(),
        })
    }

    fn parse_point(&self, s: &str) -> Result<PenPoint> {
        let fields: Vec<_> = s.split(',').map(str::trim).collect();
        if !(2..=5).contains(&fields.len()) {
            bail!("expected x,y[,pressure[,tilt_x[,tilt_y]]]");
        }
        let x = fields[0].parse().context("x must be an integer")?;
        let y = fields[1].parse().context("y must be an integer")?;
        let mut point = self.point(x, y)?;
        if let Some(value) = fields.get(2) {
            point.pressure = value.parse().context("pressure must be a number")?;
        }
        if let Some(value) = fields.get(3) {
            point.tilt_x = value.parse().context("tilt_x must be an integer")?;
        }
        if let Some(value) = fields.get(4) {
            point.tilt_y = value.parse().context("tilt_y must be an integer")?;
        }
        Ok(point)
    }

    fn stroke(&self, points: &[String], smooth: bool, duration: Option<f32>) -> Result<Request> {
        let points = points
            .iter()
            .enumerate()
            .map(|(i, s)| self.parse_point(s).with_context(|| format!("points[{i}]")))
            .collect::<Result<Vec<_>>>()?;
        validate_stroke(&points, duration)?;
        Ok(Request::PenStroke {
            points,
            smooth,
            duration,
            eraser: self.eraser,
            modifiers: self.modifiers.clone(),
        })
    }
}

fn parse_rect(s: &str) -> Result<Rect, String> {
    let v: Vec<i64> = s
        .split(',')
        .map(|p| p.trim().parse::<i64>().map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    if v.len() != 4 {
        return Err("expected x,y,w,h".into());
    }
    Ok(Rect {
        x: v[0] as i32,
        y: v[1] as i32,
        width: v[2] as u32,
        height: v[3] as u32,
    })
}

fn client(args: &Args) -> Client {
    match &args.socket {
        Some(p) => Client::new(p),
        None => Client::from_env(),
    }
}

fn open_backend(args: &Args) -> Result<Arc<dyn Backend>> {
    if let Some(dir) = &args.private {
        return Ok(Arc::new(PrivateDesktop::open(dir)?));
    }
    Ok(Arc::new(client(args)))
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .target(env_logger::Target::Stderr)
        .init();
    let args = Args::parse();
    match &args.cmd {
        Cmd::Live(options) => live::run(&client(&args), args.private.as_deref(), options),
        Cmd::Skydive(options) => {
            live::skydive::run(&client(&args), args.private.as_deref(), options)
        }
        Cmd::Decide(options) => {
            let backend = if options.needs_backend() {
                Some(open_backend(&args)?)
            } else {
                None
            };
            live::decide::run(backend.as_deref(), options)
        }
        Cmd::Providers(options) => live::config::run_providers(options),
        Cmd::Doctor => {
            let backend = open_backend(&args)?;
            let hand = match backend.handedness() {
                Some(h) => h,
                None => tokio::runtime::Runtime::new()?.block_on(handedness::detect()),
            };
            println!("{}", backend.doctor(Some(hand)));
            Ok(())
        }
        Cmd::Status => {
            let backend = open_backend(&args)?;
            print_json(&backend.call(&Request::Status)?.header.data)
        }
        Cmd::Displays => {
            let backend = open_backend(&args)?;
            print_json(&backend.call(&Request::Displays)?.header.data)
        }
        Cmd::Layout { .. } if args.private.is_some() => {
            bail!("`cua layout` is only supported with the physical cuad daemon, not --private")
        }
        #[cfg(not(feature = "dbus"))]
        Cmd::Layout { .. } => {
            bail!("layout is unavailable: cua was built without the dbus feature")
        }
        #[cfg(feature = "dbus")]
        Cmd::Layout { clear, dry_run } => {
            let c = client(&args);
            let rt = tokio::runtime::Runtime::new()?;
            if *dry_run {
                let monitors = rt.block_on(layout::query_mutter())?;
                return print_json(&serde_json::to_value(monitors)?);
            }
            let status = if *clear {
                rt.block_on(layout::set(&c, Vec::new()))?
            } else {
                rt.block_on(layout::push(&c))?
            };
            println!("{}", layout::describe(&status));
            Ok(())
        }
        Cmd::Screenshot {
            out,
            max_side,
            jpeg,
            no_cursor,
            region,
        } => {
            let backend = open_backend(&args)?;
            let reply = backend.call(&Request::Screenshot {
                max_side: *max_side,
                format: if *jpeg {
                    ImageFormat::Jpeg
                } else {
                    ImageFormat::Png
                },
                quality: None,
                cursor: Some(!*no_cursor),
                region: *region,
            })?;
            let info: ScreenshotInfo = reply.data()?;
            std::fs::write(out, &reply.payload)
                .with_context(|| format!("write {}", out.display()))?;
            eprintln!(
                "{}x{} (source {}x{}, scale {:.2}) grab {:.1} ms encode {:.1} ms -> {}",
                info.width,
                info.height,
                info.source_width,
                info.source_height,
                info.scale,
                info.grab_ms,
                info.encode_ms,
                out.display()
            );
            Ok(())
        }
        Cmd::Cursor => {
            let backend = open_backend(&args)?;
            print_json(&backend.call(&Request::Cursor)?.header.data)
        }
        Cmd::Move { x, y } => {
            let backend = open_backend(&args)?;
            backend.call(&Request::PointerMove { x: *x, y: *y }).map(|_| ())
        }
        Cmd::Click {
            x,
            y,
            button,
            count,
        } => {
            let backend = open_backend(&args)?;
            backend
                .call(&Request::Click {
                    x: *x,
                    y: *y,
                    button: button.resolve(backend.as_ref())?,
                    count: *count,
                    modifiers: vec![],
                })
                .map(|_| ())
        }
        Cmd::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            button,
        } => {
            let backend = open_backend(&args)?;
            backend
                .call(&Request::Drag {
                    from_x: *from_x,
                    from_y: *from_y,
                    to_x: *to_x,
                    to_y: *to_y,
                    button: button.resolve(backend.as_ref())?,
                    steps: 12,
                    modifiers: vec![],
                })
                .map(|_| ())
        }
        Cmd::PenClick { x, y, pen } => {
            let request = pen.click(*x, *y)?;
            open_backend(&args)?.call(&request).map(drop)
        }
        Cmd::PenStroke { points, pen, smooth, duration } => {
            let request = pen.stroke(points, *smooth, *duration)?;
            open_backend(&args)?.call(&request).map(drop)
        }
        Cmd::Scroll { x, y, dx, dy } => {
            let backend = open_backend(&args)?;
            backend
                .call(&Request::Scroll {
                    x: *x,
                    y: *y,
                    dx: *dx,
                    dy: *dy,
                    modifiers: vec![],
                })
                .map(|_| ())
        }
        Cmd::Key { combo } => {
            let backend = open_backend(&args)?;
            backend
                .call(&Request::KeyCombo {
                    keys: vec![combo.clone()],
                })
                .map(|_| ())
        }
        Cmd::Type { text } => {
            let backend = open_backend(&args)?;
            type_text(backend.as_ref(), text)
        }
        Cmd::Wake => {
            if args.private.is_some() {
                bail!("`cua wake` is only supported with the physical cuad daemon, not --private");
            }
            client(&args).call(&Request::Wake).map(|_| ())
        }
        Cmd::Focused => {
            let backend = open_backend(&args)?;
            if let Some(res) = backend.focused() {
                print!("{}", res?);
                return Ok(());
            }
            #[cfg(feature = "atspi")]
            {
                let rt = tokio::runtime::Runtime::new()?;
                let text =
                    rt.block_on(async { kmscua_mcp::atspi::Ui::connect().await?.get_focused().await })?;
                print!("{text}");
                Ok(())
            }
            #[cfg(not(feature = "atspi"))]
            bail!("focused is unavailable: cua was built without the atspi feature")
        }
        Cmd::Record(rc) => {
            if args.private.is_some() {
                bail!("`cua record` is only supported with the physical cuad daemon, not --private");
            }
            record_cmd(&client(&args), rc)
        }
        Cmd::Mcp { max_side, tools } => {
            let core = match tools.as_str() {
                "all" => false,
                "core" => true,
                other => bail!("--tools must be all or core, not {other}"),
            };
            let backend = open_backend(&args)?;
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async {
                if args.private.is_none() {
                    let c = client(&args);
                    // The daemon cannot see how the monitors are arranged; tell it
                    // before the model's first screenshot. Best effort: with one
                    // monitor, or on a compositor we cannot ask yet, the
                    // single-display default still works.
                    #[cfg(feature = "dbus")]
                    match layout::push(&c).await {
                        Ok(s) => log::info!("layout pushed:\n{}", layout::describe(&s)),
                        Err(e) => log::warn!(
                            "layout not pushed ({e:#}); capturing the first display only"
                        ),
                    }
                    #[cfg(not(feature = "dbus"))]
                    log::warn!("layout not pushed (built without the dbus feature); capturing the first display only");
                }
                kmscua_mcp::serve_stdio(
                    backend,
                    ServeOptions {
                        max_side: *max_side,
                        core_only: core,
                        ..Default::default()
                    },
                )
                .await
            })
        }
    }
}

fn record_cmd(c: &Client, rc: &RecordCmd) -> Result<()> {
    match rc {
        RecordCmd::Start {
            name,
            fps,
            max_side,
            max_seconds,
        } => {
            let r = c.call(&Request::RecordStart {
                name: name.clone(),
                fps: Some(*fps),
                max_side: Some(*max_side),
                bitrate_kbps: None,
                max_seconds: Some(*max_seconds),
                cursor: Some(true),
            })?;
            let info: RecordInfo = r.data()?;
            eprintln!(
                "recording {} {}x{} @{} fps with {}",
                info.path.as_deref().unwrap_or("?"),
                info.width,
                info.height,
                info.fps,
                info.codec.unwrap_or_default()
            );
            Ok(())
        }
        RecordCmd::Stop { out } => {
            let r = c.call(&Request::RecordStop)?;
            let info: RecordInfo = r.data()?;
            let path = PathBuf::from(info.path.clone().unwrap_or_default());
            eprintln!(
                "stopped: {:.1}s {} frames ({} dropped) finalized={} {}",
                info.seconds,
                info.frames,
                info.dropped,
                info.finalized.unwrap_or(false),
                info.error.clone().unwrap_or_default()
            );
            let started = std::time::SystemTime::now()
                - std::time::Duration::from_secs_f32(info.seconds.max(0.0));
            let source = c
                .call(&Request::Status)
                .ok()
                .and_then(|r| r.data::<kmscua_proto::Status>().ok())
                .map(|s| (s.desktop.width, s.desktop.height))
                .unwrap_or((0, 0));
            let _ = video::write_manifest(&path, &video::manifest_from(&info, started, source, &[]));
            if let Some(dest) = out {
                std::fs::copy(&path, dest).with_context(|| format!("copy to {}", dest.display()))?;
                let _ = std::fs::copy(video::manifest_path(&path), video::manifest_path(dest));
                println!("{}", dest.display());
            } else {
                println!("{}", path.display());
            }
            Ok(())
        }
        RecordCmd::Status => print_json(&c.call(&Request::RecordStatus)?.header.data),
        RecordCmd::Sheet { path, out, tiles } => {
            let dur = video::duration(path)?;
            let (png, times) = video::contact_sheet(path, dur, *tiles, 480)?;
            std::fs::write(out, png)?;
            eprintln!(
                "tiles at seconds: {}",
                times
                    .iter()
                    .map(|t| format!("{t:.1}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            println!("{}", out.display());
            Ok(())
        }
        RecordCmd::Frames {
            path,
            at,
            every,
            scene,
            region,
            max,
            max_side,
            sheet,
            out_dir,
        } => {
            let dur = video::duration(path)?;
            let crop = cli_crop(path, region)?;
            let times: Vec<f32> = if let Some(at) = at {
                at.clone()
            } else if let Some(th) = scene {
                let (_, _, fps) = video::probe(path)?;
                let (runs, n) = video::changes(path, 0.0, dur, crop, th.clamp(0.0, 1.0))?;
                eprintln!(
                    "{}",
                    video::describe_runs(
                        &runs,
                        n,
                        fps,
                        0.0,
                        dur,
                        *th,
                        if crop.is_some() {
                            "region"
                        } else {
                            "whole frame"
                        }
                    )
                );
                if runs.is_empty() {
                    vec![0.0, dur]
                } else {
                    video::run_times(&runs, fps, 0.0)
                }
            } else {
                let step = every.unwrap_or((dur / (*max as f32 - 1.0).max(1.0)).max(0.1));
                let mut v = Vec::new();
                let mut t = 0.0;
                while t <= dur + 1e-3 {
                    v.push(t);
                    t += step;
                }
                v
            };
            let times = video::thin(times, *max);
            std::fs::create_dir_all(out_dir)?;
            if *sheet {
                let cols = (times.len() as f32).sqrt().ceil().clamp(1.0, 6.0) as u32;
                let frames = video::frames_at(
                    path,
                    &times,
                    (*max_side).min((1920 / cols).max(160)),
                    crop,
                )?;
                let png = video::tile(
                    &frames.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>(),
                    cols,
                )?;
                let f = out_dir.join("sheet.png");
                std::fs::write(&f, png)?;
                eprintln!(
                    "{} tiles, {cols} across, at seconds: {}",
                    frames.len(),
                    frames
                        .iter()
                        .map(|(t, _)| format!("{t:.2}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                println!("{}", f.display());
                return Ok(());
            }
            for (t, png) in video::frames_at(path, &times, *max_side, crop)? {
                let f = out_dir.join(format!("frame-{t:07.2}.png"));
                std::fs::write(&f, png)?;
                println!("{}", f.display());
            }
            Ok(())
        }
        RecordCmd::Changes {
            path,
            region,
            threshold,
            from,
            to,
            json,
        } => {
            let dur = video::duration(path)?;
            let (_, _, fps) = video::probe(path)?;
            let crop = cli_crop(path, region)?;
            let to = to.unwrap_or(dur);
            let (runs, n) = video::changes(path, *from, to, crop, threshold.clamp(0.0, 1.0))?;
            if *json {
                let v: Vec<serde_json::Value> = runs
                    .iter()
                    .map(|r| {
                        serde_json::json!({"start": r.start, "end": r.end, "frames": r.frames, "peak": r.peak})
                    })
                    .collect();
                print_json(&serde_json::json!({
                    "frames": n,
                    "fps": fps,
                    "from": from,
                    "to": to,
                    "threshold": threshold,
                    "runs": v
                }))
            } else {
                println!(
                    "{}",
                    video::describe_runs(
                        &runs,
                        n,
                        fps,
                        *from,
                        to,
                        *threshold,
                        if crop.is_some() {
                            "region"
                        } else {
                            "whole frame"
                        }
                    )
                );
                Ok(())
            }
        }
        RecordCmd::Info { path } => print_json(&serde_json::to_value(video::read_manifest(path)?)?),
    }
}

fn print_json(v: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

#[cfg(test)]
mod pen_tests {
    use super::*;

    fn request(argv: &[&str]) -> Result<Request> {
        match Args::try_parse_from(argv)?.cmd {
            Cmd::PenClick { x, y, pen } => pen.click(x, y),
            Cmd::PenStroke { points, pen, smooth, duration } => pen.stroke(&points, smooth, duration),
            _ => unreachable!(),
        }
    }

    #[test]
    fn click_accepts_signed_tilt_and_modifiers() -> Result<()> {
        let req = request(&[
            "cua", "pen-click", "90", "23", "--tilt-x", "-64", "--tilt-y", "-10",
            "--modifiers", "ctrl+shift", "--eraser",
        ])?;
        let Request::PenClick { x, y, pressure, tilt_x, tilt_y, eraser, modifiers } = req else {
            panic!("expected pen click");
        };
        assert_eq!((x, y, pressure, tilt_x, tilt_y), (90, 23, 0.5, -64, -10));
        assert!(eraser);
        assert_eq!(modifiers, ["ctrl+shift"]);
        Ok(())
    }

    #[test]
    fn stroke_combines_defaults_and_point_overrides() -> Result<()> {
        let req = request(&[
            "cua", "pen-stroke", "10,20", "30,40,0.2,63", "50,60,1,6,7", "--pressure",
            "0.8", "--tilt-x", "20", "--tilt-y", "-15", "--smooth", "--duration", "0.4",
            "--modifiers", "shift",
        ])?;
        let Request::PenStroke { points, smooth, duration, modifiers, .. } = req else {
            panic!("expected pen stroke");
        };
        assert_eq!(points, [
            PenPoint { x: 10, y: 20, pressure: 0.8, tilt_x: 20, tilt_y: -15 },
            PenPoint { x: 30, y: 40, pressure: 0.2, tilt_x: 63, tilt_y: -15 },
            PenPoint { x: 50, y: 60, pressure: 1.0, tilt_x: 6, tilt_y: 7 },
        ]);
        assert!(smooth);
        assert_eq!(duration, Some(0.4));
        assert_eq!(modifiers, ["shift"]);
        Ok(())
    }

    #[test]
    fn rejects_invalid_pen_requests_before_dispatch() {
        for point in [
            "1", "1,2,3,4,5,6", "1.5,2", "1,NaN", "1,2,inf", "1,2,NaN", "1,2,1.1",
            "1,2,0.5,6.2", "1,2,0.5,64", "1,2,0.5,1,-65",
        ] {
            let err = request(&["cua", "pen-stroke", "1,1", point]).unwrap_err();
            assert!(err.to_string().contains("points[1]"), "{point}: {err:#}");
        }
        assert!(request(&["cua", "pen-click", "2", "3", "--pressure", "NaN"]).is_err());
        assert!(request(&["cua", "pen-click", "2", "3", "--tilt-y", "-65"]).is_err());
        assert!(request(&["cua", "pen-stroke", "1,1", "2,2", "--duration", "inf"]).is_err());
    }
}
