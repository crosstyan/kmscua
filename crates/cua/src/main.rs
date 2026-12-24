#[cfg(feature = "skydive")]
mod skydive;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
#[cfg(feature = "dbus")]
use kmscua_mcp::layout;
use kmscua_mcp::{
    handedness, private_desktop::PrivateDesktop, type_text, Backend,
};
use kmscua_proto::{
    validate_stroke, Button, Client, ImageFormat, PenPoint, Rect, Request, ScreenshotInfo,
};

#[derive(Parser, Debug)]
#[command(name = "cua", version = env!("KMSCUA_BUILD"), about)]
struct Args {
    #[arg(long, conflicts_with = "private", help = "cuad socket (or KMSCUA_SOCKET)")]
    socket: Option<PathBuf>,
    #[cfg(feature = "x11")]
    #[arg(long, conflicts_with_all = ["socket", "private"], value_name = "DISPLAY", help = "Attach to a single X screen by :N, or env for $DISPLAY")]
    x11: Option<String>,
    #[arg(help = "Use a private-desktop/start session directory (or KMSCUA_PRIVATE)")]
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
    #[cfg(feature = "skydive")]
    #[command(about = "WebRTC video and controls. Local loopback unless --connect")]
    Skydive(skydive::Options),
    #[command(about = "Check the daemon (or private desktop), the session, and helper tools")]
    Doctor,
    #[command(about = "Daemon or private desktop status JSON")]
    Status,
    #[command(about = "Connected displays")]
    Displays,
    #[command(about = "Read the monitor arrangement from GNOME or Sway and push it to cuad, so screenshots and input cover every monitor. The MCP server does this at start; run it by hand after rearranging monitors")]
    Layout {
        #[arg(long, help = "Forget the layout: back to capturing the first display only")]
        clear: bool,
        #[arg(long, help = "Print the layout as read from the compositor without pushing it")]
        dry_run: bool,
    },
    #[command(about = "Save a screenshot")]
    Screenshot {
        #[arg(short, long, default_value = "screenshot.png")]
        out: PathBuf,
        #[arg(long, help = "Longest side in pixels (default: native)")]
        max_side: Option<u32>,
        #[arg(long)]
        jpeg: bool,
        #[arg(long)]
        no_cursor: bool,
        #[arg(long, value_parser = parse_rect, help = "Crop: x,y,w,h in scanout pixels")]
        region: Option<Rect>,
    },
    #[command(about = "Where the cursor is")]
    Cursor,
    #[command(about = "Move the pointer")]
    Move { x: i32, y: i32 },
    #[command(about = "Click at a point")]
    Click {
        x: i32,
        y: i32,
        #[arg(long, default_value = "primary", value_parser = parse_button, help = "left|right|middle press that physical button; primary|secondary follow the desktop's left-handed setting")]
        button: CliButton,
        #[arg(long, default_value_t = 1)]
        count: u32,
    },
    #[command(about = "Drag from one point to another")]
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        #[arg(long, default_value = "primary", value_parser = parse_button)]
        button: CliButton,
    },
    #[command(about = "Tap the uinput stylus at desktop pixel X Y")]
    PenClick {
        x: i32,
        y: i32,
        #[command(flatten)]
        pen: PenOptions,
    },
    #[command(about = "Draw through x,y[,pressure[,tilt_x[,tilt_y]]] points. Point values override flags")]
    PenStroke {
        #[arg(required = true, value_name = "POINT")]
        points: Vec<String>,
        #[command(flatten)]
        pen: PenOptions,
        #[arg(long, help = "Curve through the points. Straight segments by default")]
        smooth: bool,
        #[arg(long, value_name = "SECONDS", help = "Travel time in seconds (0.01 to 10). By default, pace by path length")]
        duration: Option<f32>,
    },
    #[command(about = "Scroll wheel detents at a point (dy > 0 scrolls down)")]
    Scroll {
        x: i32,
        y: i32,
        #[arg(long, default_value_t = 0)]
        dx: i32,
        #[arg(long, default_value_t = 0)]
        dy: i32,
    },
    #[command(about = "Key chord, e.g. \"ctrl+shift+t\" or \"enter\"")]
    Key { combo: String },
    #[command(about = "Type text using the Wayland keyboard layout when available. Paste unmapped characters")]
    Type { text: String },
    #[command(about = "Wake a blanked display")]
    Wake,
    #[command(about = "Which app, window and element have focus, with the element's text (AT-SPI or Sway)")]
    Focused,
    #[command(about = "Run the MCP server on stdio")]
    Mcp {
        #[arg(long, help = "Screenshot size limit in pixels (default 2576)")]
        max_side: Option<u32>,
    },
}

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
    #[arg(long, default_value_t = 0.5, help = "Pressure from 0 to 1")]
    pressure: f32,
    #[arg(long, default_value_t = 0, allow_negative_numbers = true, help = "X tilt from -64 to 63")]
    tilt_x: i32,
    #[arg(long, default_value_t = 0, allow_negative_numbers = true, help = "Y tilt from -64 to 63")]
    tilt_y: i32,
    #[arg(long, help = "Use the eraser end")]
    eraser: bool,
    #[arg(long, value_name = "CHORD", help = "Keys to hold throughout the gesture, e.g. ctrl+shift")]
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

impl Args {
    fn is_cuad(&self) -> bool {
        #[cfg(feature = "x11")]
        if self.x11.is_some() { return false; }
        self.private.is_none()
    }
}

fn open_backend(args: &Args) -> Result<Arc<dyn Backend>> {
    #[cfg(feature = "x11")]
    if let Some(name) = &args.x11 {
        return Ok(Arc::new(kmscua_mcp::x11::X11::open(name)?));
    }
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
        #[cfg(feature = "skydive")]
        Cmd::Skydive(options) => {
            #[cfg(feature = "x11")]
            if args.x11.is_some() { bail!("Skydive has no X11 source"); }
            skydive::run(&client(&args), args.private.as_deref(), options)
        }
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
        Cmd::Layout { .. } if !args.is_cuad() => {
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
                let monitors = rt.block_on(layout::query())?;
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
            if !args.is_cuad() {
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
        Cmd::Mcp { max_side } => {
            let backend = open_backend(&args)?;
            let rt = tokio::runtime::Runtime::new()?;
            let result = rt.block_on(async {
                if args.is_cuad() {
                    #[cfg(feature = "dbus")]
                    let c = client(&args);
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
                kmscua_mcp::serve_stdio(backend, *max_side).await
            });
            rt.shutdown_timeout(std::time::Duration::from_secs(2));
            result
        }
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
