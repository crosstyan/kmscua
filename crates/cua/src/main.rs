mod lazy_private;
mod mcp;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use kmscua::{Client, ImageFormat, Rect, Request, ScreenshotInfo};
#[cfg(feature = "dbus")]
use kmscua_desktop::layout;
use kmscua_desktop::{private_desktop::PrivateDesktop, session::SessionPolicy, Backend};
use lazy_private::{LazyPrivateBackend, LazyPrivateConfig};

#[derive(Parser, Debug)]
#[command(name = "cua", version = env!("KMSCUA_BUILD"), about)]
struct Args {
    #[arg(
        long,
        conflicts_with_all = ["private", "private_lazy"],
        help = "cuad socket (or KMSCUA_SOCKET)"
    )]
    socket: Option<PathBuf>,
    #[cfg(feature = "x11")]
    #[arg(
        long,
        conflicts_with_all = ["socket", "private", "private_lazy"],
        value_name = "DISPLAY",
        help = "Attach to a single X screen by :N, or env for $DISPLAY"
    )]
    x11: Option<String>,
    #[arg(
        long,
        env = "KMSCUA_PRIVATE",
        conflicts_with = "private_lazy",
        value_name = "DIR",
        help = "Use a private-desktop/start session"
    )]
    private: Option<PathBuf>,
    #[arg(
        long,
        conflicts_with_all = ["socket", "private"],
        help = "Launch an owned private Sway desktop lazily on the first MCP tool call"
    )]
    private_lazy: bool,
    #[arg(
        long,
        requires = "private_lazy",
        value_name = "WIDTHxHEIGHT",
        help = "Lazy private desktop resolution (default 1280x720)"
    )]
    size: Option<String>,
    #[arg(long, requires = "private_lazy", help = "Enable private Xwayland in --private-lazy mode")]
    xwayland: bool,
    #[arg(long, requires = "private_lazy", help = "Enable private wlroots tablet in --private-lazy mode")]
    tablet: bool,
    #[arg(
        long,
        requires = "private_lazy",
        value_name = "SIZE",
        help = "Optional cgroup v2 MemoryMax cap for --private-lazy (e.g. 512M or 4G)"
    )]
    memory_max: Option<String>,
    #[arg(
        long,
        requires_all = ["private_lazy", "memory_max"],
        value_name = "SIZE",
        help = "Optional cgroup v2 MemorySwapMax cap for --private-lazy (0, MiB or GiB)"
    )]
    memory_swap_max: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    #[command(about = "Check the selected desktop and session helpers")]
    Doctor,
    #[command(about = "Desktop status as JSON")]
    Status,
    #[command(about = "Connected displays")]
    Displays,
    #[command(
        about = "Read the monitor arrangement from GNOME or Sway and push it to cuad, so screenshots and input cover every monitor. The MCP server does this at start; run it by hand after rearranging monitors"
    )]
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
        #[arg(long, allow_hyphen_values = true, value_parser = parse_rect, help = "Crop: x,y,w,h in scanout pixels")]
        region: Option<Rect>,
    },
    #[command(about = "Where the cursor is")]
    Cursor,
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

fn parse_rect(s: &str) -> Result<Rect> {
    let mut parts = s.split(',').map(str::trim);
    let mut next = || parts.next().context("expected x,y,width,height");
    let rect =
        Rect { x: next()?.parse()?, y: next()?.parse()?, width: next()?.parse()?, height: next()?.parse()? };
    if parts.next().is_some() || rect.width == 0 || rect.height == 0 {
        bail!("expected x,y,width,height with positive dimensions");
    }
    Ok(rect)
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
        if self.x11.is_some() {
            return false;
        }
        !self.private_lazy && self.private.is_none()
    }

    fn validate_before_runtime(&self) -> Result<Option<LazyPrivateConfig>> {
        if let Cmd::Mcp { max_side: Some(0) } = &self.cmd {
            bail!("--max-side must be > 0");
        }
        if !self.private_lazy {
            return Ok(None);
        }
        ensure!(self.socket.is_none(), "--private-lazy cannot be combined with --socket");
        ensure!(self.private.is_none(), "--private-lazy cannot be combined with --private or KMSCUA_PRIVATE");
        #[cfg(feature = "x11")]
        ensure!(self.x11.is_none(), "--private-lazy cannot be combined with --x11");
        ensure!(matches!(self.cmd, Cmd::Mcp { .. }), "--private-lazy is only supported with `cua mcp`");
        let cfg = LazyPrivateConfig::from_cli(
            self.size.as_deref(),
            self.xwayland,
            self.tablet,
            self.memory_max.as_deref(),
            self.memory_swap_max.as_deref(),
        )?;
        Ok(Some(cfg))
    }
}

fn open_backend(args: &Args) -> Result<Arc<dyn Backend>> {
    #[cfg(feature = "x11")]
    if let Some(name) = &args.x11 {
        return Ok(Arc::new(kmscua_desktop::x11::X11::open(name)?));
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
    if let Some(lazy_cfg) = args.validate_before_runtime()? {
        let Cmd::Mcp { max_side } = &args.cmd else {
            unreachable!("validated --private-lazy requires Cmd::Mcp");
        };
        let lazy = Arc::new(LazyPrivateBackend::new(lazy_cfg));
        let policy = SessionPolicy::resolve(&*lazy);
        // Idle lazy stdio uses `enable_time()` ONLY (no Tokio I/O reactor or signal socketpair)
        // so `initialize` and `tools/list` create zero sockets, zero children, and zero temp dirs;
        // transient `stdout` blocking-pool workers retire quickly after discovery bursts, leaving
        // only main + 1 stdin reader thread at steady-state idle.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .thread_keep_alive(Duration::from_millis(200))
            .build()?;
        let result = rt.block_on(mcp::serve_stdio_lazy(lazy, policy, *max_side));
        rt.shutdown_timeout(Duration::from_secs(2));
        return result;
    }

    let runtime = || tokio::runtime::Builder::new_current_thread().enable_all().build();
    let backend = open_backend(&args)?;
    match &args.cmd {
        Cmd::Doctor => {
            let policy = SessionPolicy::resolve(&*backend);
            let hand = runtime()?.block_on(policy.detect_handedness(&*backend));
            println!("{}", backend.doctor(Some(hand)));
            Ok(())
        }
        Cmd::Status => print_json(&backend.call(&Request::Status)?.header.data),
        Cmd::Displays => print_json(&backend.call(&Request::Displays)?.header.data),
        Cmd::Layout { .. } if !args.is_cuad() => {
            bail!("`cua layout` requires cuad")
        }
        #[cfg(not(feature = "dbus"))]
        Cmd::Layout { .. } => {
            bail!("layout is unavailable: cua was built without the dbus feature")
        }
        #[cfg(feature = "dbus")]
        Cmd::Layout { clear, dry_run } => {
            let c = client(&args);
            let policy = SessionPolicy::resolve(&*backend);
            let rt = runtime()?;
            if *dry_run {
                let monitors = rt.block_on(policy.query_layout())?;
                return print_json(&serde_json::to_value(monitors)?);
            }
            let status = if *clear {
                rt.block_on(layout::set(&c, Vec::new()))?
            } else {
                rt.block_on(policy.push_layout(&c))?
            };
            println!("{}", layout::describe(&status));
            Ok(())
        }
        Cmd::Screenshot { out, max_side, jpeg, no_cursor, region } => {
            let reply = backend.call(&Request::Screenshot {
                max_side: *max_side,
                format: if *jpeg { ImageFormat::Jpeg } else { ImageFormat::Png },
                quality: None,
                cursor: Some(!*no_cursor),
                region: *region,
            })?;
            let info: ScreenshotInfo = reply.data()?;
            std::fs::write(out, &reply.payload).with_context(|| format!("write {}", out.display()))?;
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
        Cmd::Cursor => print_json(&backend.call(&Request::Cursor)?.header.data),
        Cmd::Wake => {
            if !args.is_cuad() {
                bail!("`cua wake` requires cuad");
            }
            client(&args).call(&Request::Wake).map(|_| ())
        }
        Cmd::Focused => {
            let policy = SessionPolicy::resolve(&*backend);
            if let Some(res) = policy.focused_without_atspi(&*backend) {
                print!("{}", res?);
                return Ok(());
            }
            #[cfg(feature = "atspi")]
            {
                let rt = runtime()?;
                let text =
                    rt.block_on(async { kmscua_desktop::atspi::Ui::connect().await?.get_focused().await })?;
                print!("{text}");
                Ok(())
            }
            #[cfg(not(feature = "atspi"))]
            bail!("focused is unavailable: cua was built without the atspi feature")
        }
        Cmd::Mcp { max_side } => {
            let policy = SessionPolicy::resolve(&*backend);
            let rt = runtime()?;
            let result = rt.block_on(async {
                if args.is_cuad() && policy.can_auto_layout() {
                    #[cfg(feature = "dbus")]
                    let c = client(&args);
                    #[cfg(feature = "dbus")]
                    match policy.push_layout(&c).await {
                        Ok(s) => log::info!("layout pushed:\n{}", layout::describe(&s)),
                        Err(e) => log::warn!(
                            "layout not pushed ({e:#}); capturing the first display only"
                        ),
                    }
                    #[cfg(not(feature = "dbus"))]
                    log::warn!("layout not pushed (built without the dbus feature); capturing the first display only");
                } else if args.is_cuad() && policy.is_isolated() {
                    log::info!(
                        "skipping ambient layout push for non-seat0 daemon ({})",
                        policy.seat().unwrap_or("unknown")
                    );
                }
                mcp::serve_stdio(backend, policy, *max_side).await
            });
            rt.shutdown_timeout(Duration::from_secs(2));
            result
        }
    }
}

fn print_json(v: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

#[test]
fn crop_accepts_negative_origins_without_wrapping() {
    let region = parse_rect("-2,-1,12,45").unwrap();
    assert_eq!((region.x, region.y), (-2, -1));
    for bad in ["2147483648,0,1,1", "0,1,-1,1", "0,0,0,0", "0,0,1", "0,0,1,1,1"] {
        assert!(parse_rect(bad).is_err(), "{bad}");
    }
}

#[test]
fn private_lazy_cli_flags_enforce_conflicts_subcommands_and_static_idle_traits() {
    // Valid lazy MCP invocations (default and full options, works with and without x11 feature).
    let base = Args::try_parse_from(["cua", "--private-lazy", "mcp"]).unwrap();
    assert!(!base.is_cuad());
    let cfg0 = base.validate_before_runtime().unwrap().unwrap();
    assert_eq!((cfg0.size.as_str(), cfg0.width, cfg0.height), ("1280x720", 1280, 720));
    assert!(!cfg0.xwayland && !cfg0.tablet && cfg0.memory_max.is_none());

    let full = Args::try_parse_from([
        "cua",
        "--private-lazy",
        "--size",
        "960X720",
        "--xwayland",
        "--tablet",
        "--memory-max",
        "512M",
        "--memory-swap-max",
        "0",
        "mcp",
        "--max-side",
        "1024",
    ])
    .unwrap();
    assert!(!full.is_cuad());
    let cfg_full = full.validate_before_runtime().unwrap().unwrap();
    assert_eq!(cfg_full.size, "960x720");
    assert!(cfg_full.xwayland && cfg_full.tablet);
    assert_eq!(cfg_full.memory_max.as_deref(), Some("512M"));
    assert_eq!(cfg_full.memory_swap_max.as_deref(), Some("0"));

    // Static idle traits on LazyPrivateBackend require zero IPC and freeze backend-owned policy.
    let lazy_pen = LazyPrivateBackend::new(cfg_full);
    assert_eq!(SessionPolicy::resolve(&lazy_pen), SessionPolicy::backend_owned());
    assert!(lazy_pen.supports_pen());
    assert!(!lazy_pen.supports_holds());
    assert!(lazy_pen.types_unicode());
    assert!(lazy_pen.requires_layout_guard());
    assert!(matches!(lazy_pen.endpoint(), kmscua_desktop::backend::Endpoint::Untracked));
    assert_eq!(lazy_pen.window_count(), None);

    // Lazy options without --private-lazy must be rejected by Clap.
    for missing_lazy in [
        &["cua", "--size", "800x600", "mcp"][..],
        &["cua", "--xwayland", "mcp"][..],
        &["cua", "--tablet", "mcp"][..],
        &["cua", "--memory-max", "512M", "mcp"][..],
        &["cua", "--private-lazy", "--memory-swap-max", "0", "mcp"][..],
        &["cua", "--private-lazy", "--socket", "/tmp/cuad.sock", "mcp"][..],
        &["cua", "--private-lazy", "--private", "/tmp/pdir", "mcp"][..],
    ] {
        assert!(Args::try_parse_from(missing_lazy).is_err(), "accepted {missing_lazy:?}");
    }

    #[cfg(feature = "x11")]
    assert!(Args::try_parse_from(["cua", "--private-lazy", "--x11", ":99", "mcp"]).is_err());

    // Non-mcp subcommands and --max-side 0 must be rejected before runtime creation.
    for bad_runtime in [
        &["cua", "--private-lazy", "doctor"][..],
        &["cua", "--private-lazy", "status"][..],
        &["cua", "--private-lazy", "displays"][..],
        &["cua", "--private-lazy", "layout"][..],
        &["cua", "--private-lazy", "screenshot"][..],
        &["cua", "--private-lazy", "cursor"][..],
        &["cua", "--private-lazy", "wake"][..],
        &["cua", "--private-lazy", "focused"][..],
        &["cua", "--private-lazy", "--size", "100x100", "mcp"][..],
        &["cua", "--private-lazy", "--memory-max", "2048G", "mcp"][..],
        &["cua", "--private-lazy", "mcp", "--max-side", "0"][..],
        &["cua", "mcp", "--max-side", "0"][..],
    ] {
        let parsed = Args::try_parse_from(bad_runtime).unwrap();
        assert!(parsed.validate_before_runtime().is_err(), "accepted {bad_runtime:?}");
    }
}
