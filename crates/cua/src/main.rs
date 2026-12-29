mod lazy_private;
mod mcp;

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use kmscua::{Client, ImageFormat, Rect, Request, ScreenshotInfo};
#[cfg(feature = "dbus")]
use kmscua_desktop::layout;
use kmscua_desktop::{
    backend::{TaggedClient, VIRTUAL_SOCKET},
    private_desktop::PrivateDesktop,
    private_host::{self, StartMode, StartOptions},
    session::SessionPolicy,
    Backend,
};
use lazy_private::{LazyPrivateBackend, LazyPrivateConfig};

#[derive(Parser, Debug)]
#[command(name = "cua", version = env!("KMSCUA_BUILD"), about)]
struct Args {
    #[arg(
        long,
        conflicts_with_all = ["socket", "private", "private_lazy"],
        value_name = "SPEC",
        help = "Backend spec: kms[:<socket>], sway:lazy, sway:<dir>, virtual[:<socket>], or x11[:<display>]"
    )]
    backend: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["backend", "private", "private_lazy"],
        help = "cuad socket (or KMSCUA_SOCKET); alias for --backend kms:<socket>"
    )]
    socket: Option<PathBuf>,
    #[cfg(feature = "x11")]
    #[arg(
        long,
        conflicts_with_all = ["backend", "socket", "private", "private_lazy"],
        value_name = "DISPLAY",
        help = "Attach to a single X screen by :N, or env for $DISPLAY; alias for --backend x11[:<display>]"
    )]
    x11: Option<String>,
    #[arg(
        long,
        conflicts_with_all = ["backend", "socket", "private_lazy"],
        value_name = "DIR",
        help = "Use a `cua private start` session (or KMSCUA_PRIVATE); alias for --backend sway:<dir>"
    )]
    private: Option<PathBuf>,
    #[arg(
        long,
        conflicts_with_all = ["backend", "socket", "private"],
        help = "Launch an owned private Sway desktop lazily on the first MCP tool call; alias for --backend sway:lazy"
    )]
    private_lazy: bool,
    #[arg(
        long,
        value_name = "WIDTHxHEIGHT",
        help = "Lazy private desktop resolution (default 1280x720; requires --backend sway:lazy or --private-lazy)"
    )]
    size: Option<String>,
    #[arg(long, help = "Enable private Xwayland (requires --backend sway:lazy or --private-lazy)")]
    xwayland: bool,
    #[arg(long, help = "Enable private wlroots tablet (requires --backend sway:lazy or --private-lazy)")]
    tablet: bool,
    #[arg(
        long,
        value_name = "SIZE",
        help = "Optional cgroup v2 MemoryMax cap (e.g. 512M or 4G; requires --backend sway:lazy or --private-lazy)"
    )]
    memory_max: Option<String>,
    #[arg(
        long,
        requires = "memory_max",
        value_name = "SIZE",
        help = "Optional cgroup v2 MemorySwapMax cap (0, MiB or GiB; requires --memory-max)"
    )]
    memory_swap_max: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum PrivateCmd {
    #[command(about = "Start a headless Sway private desktop session")]
    Start {
        #[arg(value_name = "SESSION-DIR")]
        directory: Option<PathBuf>,
        #[arg(long, default_value = "1280x720", value_name = "WIDTHxHEIGHT")]
        size: String,
        #[arg(long, help = "Enable the private wlroots tablet")]
        tablet: bool,
        #[arg(long, help = "Enable a private X11 display")]
        xwayland: bool,
        #[arg(long, value_name = "SIZE", help = "Optional cgroup v2 MemoryMax cap (e.g. 512M or 4G)")]
        memory_max: Option<String>,
        #[arg(long, value_name = "SIZE", help = "Optional cgroup v2 MemorySwapMax cap (0, MiB or GiB)")]
        memory_swap_max: Option<String>,
        #[arg(long, value_name = "CUA", help = "Supervise `cua --private DIR mcp` on stdio")]
        mcp: Option<PathBuf>,
        #[arg(long, value_name = "PIXELS", help = "Forward --max-side to `cua mcp`")]
        max_side: Option<u32>,
        #[arg(long, hide = true)]
        lazy_session: bool,
        #[arg(long, hide = true)]
        exit_on_stdin_eof: bool,
        #[arg(last = true, allow_hyphen_values = true, value_name = "PROGRAM")]
        program: Vec<OsString>,
    },
    #[command(about = "Run a program inside a private desktop session with sanitized guest environment")]
    Run {
        #[arg(value_name = "SESSION-DIR")]
        directory: PathBuf,
        #[arg(last = true, required = true, allow_hyphen_values = true, value_name = "PROGRAM")]
        program: Vec<OsString>,
    },
    #[command(about = "Send a control command to a running private desktop session")]
    Control {
        #[arg(value_name = "SESSION-DIR")]
        directory: PathBuf,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, value_name = "ARGS")]
        args: Vec<OsString>,
    },
}

#[derive(Subcommand, Debug)]
enum Cmd {
    #[command(subcommand, about = "Start, control, or launch apps inside a private headless Sway desktop")]
    Private(PrivateCmd),
    #[command(about = "List supported desktop backends and --backend specs")]
    Backends,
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

#[derive(Debug, PartialEq, Eq)]
enum SelectedBackend {
    LegacySocket(Option<PathBuf>),
    Kms(PathBuf),
    Virtual(PathBuf),
    SwayAttach(PathBuf),
    SwayLazy(LazyPrivateConfig),
    X11(String),
}

impl SelectedBackend {
    fn is_cuad(&self) -> bool {
        matches!(self, Self::LegacySocket(_) | Self::Kms(_) | Self::Virtual(_))
    }

    fn cuad_client(&self) -> Option<Client> {
        match self {
            Self::LegacySocket(None) => Some(Client::from_env()),
            Self::LegacySocket(Some(p)) | Self::Kms(p) | Self::Virtual(p) => Some(Client::new(p)),
            _ => None,
        }
    }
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

fn format_backends_table() -> String {
    let x11_note = if cfg!(feature = "x11") {
        "Xvfb / X11 via MIT-SHM + XTEST (default $DISPLAY)"
    } else {
        "Xvfb / X11 (unavailable: built without x11 feature)"
    };
    format!(
        concat!(
            "BACKEND  SPEC                    MODE             DESCRIPTION\n",
            "kms      kms[:<socket>]          physical         Physical cuad (default {kms})\n",
            "sway     sway:lazy | sway:<dir>  offscreen, lazy  Headless Sway (zero-idle lazy MCP or attach)\n",
            "virtual  virtual[:<socket>]      offscreen        vkms cuad-virtual (default {virt})\n",
            "x11      x11[:<display>]         offscreen        {x11}\n",
        ),
        kms = kmscua::DEFAULT_SOCKET,
        virt = VIRTUAL_SOCKET,
        x11 = x11_note,
    )
}

fn build_start_options(cmd: PrivateCmd, dangling_double_dash: bool) -> Result<StartOptions> {
    let PrivateCmd::Start {
        directory,
        size,
        tablet,
        xwayland,
        memory_max,
        memory_swap_max,
        mcp,
        max_side,
        lazy_session,
        exit_on_stdin_eof,
        program,
    } = cmd
    else {
        unreachable!("expected PrivateCmd::Start");
    };
    ensure!(!(dangling_double_dash && program.is_empty()), "a program is required after --");
    if lazy_session {
        ensure!(exit_on_stdin_eof, "--lazy-session requires --exit-on-stdin-eof");
        ensure!(
            directory.is_none() && mcp.is_none() && program.is_empty() && max_side.is_none(),
            "--lazy-session cannot be combined with DIR, --mcp, or -- PROGRAM"
        );
    } else {
        ensure!(directory.is_some(), "the following arguments are required: SESSION-DIR");
    }
    ensure!(!(exit_on_stdin_eof && mcp.is_some()), "cannot combine --exit-on-stdin-eof with --mcp");
    ensure!(!(mcp.is_some() && !program.is_empty()), "cannot combine --mcp with -- PROGRAM");
    if let Some(ms) = max_side {
        ensure!(mcp.is_some() && ms > 0, "--max-side requires --mcp and must be > 0");
    }
    ensure!(!(memory_swap_max.is_some() && memory_max.is_none()), "--memory-swap-max requires --memory-max");
    let (_, width, height) = private_host::parse_size(Some(&size))?;
    let max_parsed = memory_max.as_deref().map(|m| private_host::parse_memory_limit(m, false)).transpose()?;
    let swap_parsed =
        memory_swap_max.as_deref().map(|s| private_host::parse_memory_limit(s, true)).transpose()?;
    let mode = if lazy_session {
        StartMode::Lazy
    } else if let Some(cua) = mcp {
        StartMode::Mcp { cua, max_side }
    } else if !program.is_empty() {
        StartMode::Program(program)
    } else {
        StartMode::Idle
    };
    let opts = StartOptions {
        directory,
        width,
        height,
        tablet,
        xwayland,
        memory_max: max_parsed,
        memory_swap_max: swap_parsed,
        exit_on_stdin_eof,
        mode,
    };
    opts.validate()?;
    Ok(opts)
}

fn dispatch_private(cmd: PrivateCmd) -> ! {
    let dangling_dd = std::env::args_os().last().is_some_and(|a| a == "--");
    let res = match cmd {
        cmd @ PrivateCmd::Start { .. } => build_start_options(cmd, dangling_dd).and_then(private_host::start),
        PrivateCmd::Run { directory, program } => private_host::run(&directory, &program),
        PrivateCmd::Control { directory, args } => private_host::control(&directory, &args),
    };
    match res {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "private desktop: {err:#}");
            std::process::exit(1);
        }
    }
}

impl Args {
    fn has_lazy_opts(&self) -> bool {
        self.size.is_some()
            || self.xwayland
            || self.tablet
            || self.memory_max.is_some()
            || self.memory_swap_max.is_some()
    }

    fn has_explicit_selector(&self) -> bool {
        #[cfg(feature = "x11")]
        if self.x11.is_some() {
            return true;
        }
        self.backend.is_some() || self.socket.is_some() || self.private.is_some() || self.private_lazy
    }

    fn validate_private_outer_args(&self) -> Result<()> {
        if self.has_lazy_opts() {
            bail!(
                "--size, --xwayland, --tablet, --memory-max, and --memory-swap-max belong after `cua private start`, not before `private`"
            );
        }
        if self.has_explicit_selector() {
            bail!("backend selector flags cannot be combined with `cua private`");
        }
        Ok(())
    }

    fn parse_backend_spec(&self, spec: &str) -> Result<SelectedBackend> {
        if spec == "kms" {
            return Ok(SelectedBackend::Kms(PathBuf::from(kmscua::DEFAULT_SOCKET)));
        }
        if let Some(sock) = spec.strip_prefix("kms:") {
            ensure!(!sock.is_empty(), "--backend kms:<socket> requires a non-empty socket path");
            return Ok(SelectedBackend::Kms(PathBuf::from(sock)));
        }
        if spec == "sway:lazy" {
            let cfg = LazyPrivateConfig::from_cli(
                self.size.as_deref(),
                self.xwayland,
                self.tablet,
                self.memory_max.as_deref(),
                self.memory_swap_max.as_deref(),
            )?;
            return Ok(SelectedBackend::SwayLazy(cfg));
        }
        if let Some(dir) = spec.strip_prefix("sway:") {
            ensure!(!dir.is_empty(), "--backend sway:<dir> requires a non-empty session directory");
            return Ok(SelectedBackend::SwayAttach(PathBuf::from(dir)));
        }
        if spec == "sway" {
            bail!("--backend sway requires either sway:lazy or sway:<dir>");
        }
        if spec == "virtual" {
            return Ok(SelectedBackend::Virtual(PathBuf::from(VIRTUAL_SOCKET)));
        }
        if let Some(sock) = spec.strip_prefix("virtual:") {
            ensure!(!sock.is_empty(), "--backend virtual:<socket> requires a non-empty socket path");
            return Ok(SelectedBackend::Virtual(PathBuf::from(sock)));
        }
        if spec == "x11" {
            return Ok(SelectedBackend::X11("env".to_owned()));
        }
        if let Some(display) = spec.strip_prefix("x11:") {
            ensure!(!display.is_empty(), "--backend x11:<display> requires a non-empty display name");
            return Ok(SelectedBackend::X11(display.to_owned()));
        }
        bail!(
            "unknown backend {spec:?}; expected kms[:<socket>], sway:lazy, sway:<dir>, virtual[:<socket>], or x11[:<display>] (run `cua backends` for details)"
        );
    }

    fn resolve_selected_backend(&self) -> Result<SelectedBackend> {
        let env_private = std::env::var_os("KMSCUA_PRIVATE");
        self.resolve_selected_backend_with_env(env_private.as_deref())
    }

    fn resolve_selected_backend_with_env(&self, env_private: Option<&OsStr>) -> Result<SelectedBackend> {
        if let Cmd::Mcp { max_side: Some(0) } = &self.cmd {
            bail!("--max-side must be > 0");
        }
        let has_explicit_other = {
            #[cfg(feature = "x11")]
            let x11_set = self.x11.is_some();
            #[cfg(not(feature = "x11"))]
            let x11_set = false;
            self.backend.is_some() || self.private_lazy || self.socket.is_some() || x11_set
        };
        if self.private.is_none() {
            if let Some(raw_env) = env_private {
                if has_explicit_other {
                    if !raw_env.is_empty() {
                        bail!("KMSCUA_PRIVATE cannot be combined with explicit backend selector flags");
                    }
                } else if raw_env.is_empty() {
                    bail!("KMSCUA_PRIVATE is set to an empty path");
                }
            }
        }
        let selected = if let Some(spec) = &self.backend {
            self.parse_backend_spec(spec)?
        } else if self.private_lazy {
            let cfg = LazyPrivateConfig::from_cli(
                self.size.as_deref(),
                self.xwayland,
                self.tablet,
                self.memory_max.as_deref(),
                self.memory_swap_max.as_deref(),
            )?;
            SelectedBackend::SwayLazy(cfg)
        } else if let Some(dir) = &self.private {
            SelectedBackend::SwayAttach(dir.clone())
        } else if let Some(sock) = &self.socket {
            SelectedBackend::LegacySocket(Some(sock.clone()))
        } else {
            #[cfg(feature = "x11")]
            if let Some(display) = &self.x11 {
                SelectedBackend::X11(display.clone())
            } else if let Some(raw_env) = env_private {
                SelectedBackend::SwayAttach(PathBuf::from(raw_env))
            } else {
                SelectedBackend::LegacySocket(None)
            }
            #[cfg(not(feature = "x11"))]
            if let Some(raw_env) = env_private {
                SelectedBackend::SwayAttach(PathBuf::from(raw_env))
            } else {
                SelectedBackend::LegacySocket(None)
            }
        };

        if matches!(selected, SelectedBackend::SwayLazy(_)) {
            ensure!(
                matches!(self.cmd, Cmd::Mcp { .. }),
                "`--backend sway:lazy` / `--private-lazy` is only supported with `cua mcp`"
            );
        } else {
            ensure!(
                !self.has_lazy_opts(),
                "--size, --xwayland, --tablet, --memory-max, and --memory-swap-max require --backend sway:lazy or --private-lazy"
            );
        }
        if matches!(selected, SelectedBackend::X11(_)) {
            #[cfg(not(feature = "x11"))]
            bail!("x11 backend is unavailable: cua was built without the x11 feature");
        }
        Ok(selected)
    }
}

fn open_backend(selected: &SelectedBackend) -> Result<Arc<dyn Backend>> {
    match selected {
        SelectedBackend::LegacySocket(None) => Ok(Arc::new(Client::from_env())),
        SelectedBackend::LegacySocket(Some(sock)) => Ok(Arc::new(Client::new(sock))),
        SelectedBackend::Kms(sock) => Ok(Arc::new(TaggedClient::kms(Client::new(sock)))),
        SelectedBackend::Virtual(sock) => Ok(Arc::new(TaggedClient::virtual_kms(Client::new(sock)))),
        SelectedBackend::SwayAttach(dir) => Ok(Arc::new(PrivateDesktop::open(dir)?)),
        SelectedBackend::X11(display) => {
            #[cfg(feature = "x11")]
            {
                Ok(Arc::new(kmscua_desktop::x11::X11::open(display)?))
            }
            #[cfg(not(feature = "x11"))]
            {
                let _ = display;
                bail!("x11 backend is unavailable: cua was built without the x11 feature")
            }
        }
        SelectedBackend::SwayLazy(_) => unreachable!("lazy backend handled before open_backend"),
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    // Dispatch `cua private` BEFORE backend selection, logging, or Tokio (ignoring ambient env
    // selectors, while rejecting misplaced outer CLI flags like `cua --memory-max ... private start`).
    if matches!(args.cmd, Cmd::Private(_)) {
        if let Err(err) = args.validate_private_outer_args() {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "cua: {err:#}");
            std::process::exit(2);
        }
        let Cmd::Private(private_cmd) = args.cmd else {
            unreachable!();
        };
        dispatch_private(private_cmd);
    }

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .target(env_logger::Target::Stderr)
        .init();

    if matches!(args.cmd, Cmd::Backends) {
        if args.backend.is_none() && !args.private_lazy && !args.has_lazy_opts() {
            print!("{}", format_backends_table());
            return Ok(());
        }
    }
    let selected = args.resolve_selected_backend()?;
    if matches!(args.cmd, Cmd::Backends) {
        print!("{}", format_backends_table());
        return Ok(());
    }
    if let SelectedBackend::SwayLazy(lazy_cfg) = selected {
        let Cmd::Mcp { max_side } = &args.cmd else {
            unreachable!("validated lazy backend requires Cmd::Mcp");
        };
        let lazy = Arc::new(LazyPrivateBackend::new(lazy_cfg));
        let policy = SessionPolicy::resolve(&*lazy);
        // Idle lazy stdio uses `enable_time()` ONLY (no Tokio I/O reactor or signal socketpair)
        // with standard blocking stdio so `initialize` and `tools/list` never mutate caller
        // `O_NONBLOCK` flags, never busy-poll, and settle cleanly to `["cua", "tokio-rt-worker"]`
        // with zero sockets, zero children, and zero temp dirs.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .thread_keep_alive(Duration::from_millis(200))
            .build()?;
        let result = rt.block_on(mcp::serve_stdio_lazy(lazy, policy, *max_side));
        rt.shutdown_timeout(Duration::from_secs(2));
        return result;
    }

    let runtime = || tokio::runtime::Builder::new_current_thread().enable_all().build();
    let backend = open_backend(&selected)?;
    match &args.cmd {
        Cmd::Private(_) | Cmd::Backends => unreachable!(),
        Cmd::Doctor => {
            let policy = SessionPolicy::resolve(&*backend);
            let hand = runtime()?.block_on(policy.detect_handedness(&*backend));
            println!("{}", backend.doctor(Some(hand)));
            Ok(())
        }
        Cmd::Status => print_json(&backend.call(&Request::Status)?.header.data),
        Cmd::Displays => print_json(&backend.call(&Request::Displays)?.header.data),
        Cmd::Layout { .. } if !selected.is_cuad() => bail!("`cua layout` requires cuad"),
        #[cfg(not(feature = "dbus"))]
        Cmd::Layout { .. } => bail!("layout is unavailable: cua was built without the dbus feature"),
        #[cfg(feature = "dbus")]
        Cmd::Layout { clear, dry_run } => {
            let c = selected.cuad_client().expect("validated cuad backend");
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
            let Some(c) = selected.cuad_client() else {
                bail!("`cua wake` requires cuad");
            };
            c.call(&Request::Wake).map(|_| ())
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
                if selected.is_cuad() && policy.can_auto_layout() {
                    #[cfg(feature = "dbus")]
                    let c = selected.cuad_client().expect("validated cuad backend");
                    #[cfg(feature = "dbus")]
                    match policy.push_layout(&c).await {
                        Ok(s) => log::info!("layout pushed:\n{}", layout::describe(&s)),
                        Err(e) => {
                            log::warn!("layout not pushed ({e:#}); capturing the first display only")
                        }
                    }
                    #[cfg(not(feature = "dbus"))]
                    log::warn!("layout not pushed (built without the dbus feature); capturing the first display only");
                } else if selected.is_cuad() && policy.is_isolated() {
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
fn private_subcommands_parse_signed_args_program_and_exclusions() {
    let p_start = Args::try_parse_from([
        "cua",
        "private",
        "start",
        "/tmp/s",
        "--size",
        "960x720",
        "--tablet",
        "--xwayland",
        "--memory-max",
        "512M",
        "--memory-swap-max",
        "0",
        "--",
        "demo",
        "-f",
        "--opt=1",
    ])
    .unwrap();
    let Cmd::Private(cmd) = p_start.cmd else { panic!("expected Private") };
    let opts = build_start_options(cmd, false).unwrap();
    assert_eq!(opts.directory, Some(PathBuf::from("/tmp/s")));
    assert_eq!((opts.width, opts.height), (960, 720));
    assert!(opts.tablet && opts.xwayland);
    assert_eq!(opts.memory_max, Some(("512M".into(), 512 << 20)));
    assert_eq!(opts.memory_swap_max, Some(("0".into(), 0)));
    assert_eq!(opts.mode, StartMode::Program(vec!["demo".into(), "-f".into(), "--opt=1".into()]));

    let p_lazy = Args::try_parse_from([
        "cua",
        "private",
        "start",
        "--lazy-session",
        "--exit-on-stdin-eof",
        "--size",
        "640x480",
    ])
    .unwrap();
    let Cmd::Private(cmd_l) = p_lazy.cmd else { panic!("expected Private") };
    assert_eq!(build_start_options(cmd_l, false).unwrap().mode, StartMode::Lazy);

    // Mode exclusions fail cleanly.
    let bad_lazy = Args::try_parse_from(["cua", "private", "start", "--lazy-session", "/tmp/s"]).unwrap();
    let Cmd::Private(c_bl) = bad_lazy.cmd else { panic!() };
    assert!(build_start_options(c_bl, false).is_err());

    let bad_dd = Args::try_parse_from(["cua", "private", "start", "/tmp/s", "--"]).unwrap();
    let Cmd::Private(c_dd) = bad_dd.cmd else { panic!() };
    assert!(build_start_options(c_dd, true).is_err());

    // `cua private run` preserves hyphenated args.
    let p_run =
        Args::try_parse_from(["cua", "private", "run", "/tmp/s", "--", "env", "-u", "FOO", "demo"]).unwrap();
    let Cmd::Private(PrivateCmd::Run { directory, program }) = p_run.cmd else { panic!() };
    assert_eq!(directory, PathBuf::from("/tmp/s"));
    assert_eq!(program, vec![OsString::from("env"), "-u".into(), "FOO".into(), "demo".into()]);

    // `cua private control` preserves negative coordinates AND `run -- ...`.
    let p_scroll =
        Args::try_parse_from(["cua", "private", "control", "/tmp/s", "scroll", "60", "160", "0", "-2"])
            .unwrap();
    let Cmd::Private(PrivateCmd::Control { directory, args }) = p_scroll.cmd else { panic!() };
    assert_eq!(directory, PathBuf::from("/tmp/s"));
    assert_eq!(args, vec![OsString::from("scroll"), "60".into(), "160".into(), "0".into(), "-2".into()]);

    let p_crun =
        Args::try_parse_from(["cua", "private", "control", "/tmp/s", "run", "--", "demo", "-x"]).unwrap();
    let Cmd::Private(PrivateCmd::Control { args, .. }) = p_crun.cmd else { panic!() };
    assert_eq!(args, vec![OsString::from("run"), "--".into(), "demo".into(), "-x".into()]);

    // Outer lazy or selector flags placed before `private` are rejected rather than silently dropped.
    for misplaced in [
        &["cua", "--memory-max", "512M", "private", "start", "/tmp/s"][..],
        &["cua", "--size", "640x480", "private", "start", "/tmp/s"][..],
        &["cua", "--tablet", "private", "start", "/tmp/s"][..],
        &["cua", "--xwayland", "private", "start", "/tmp/s"][..],
        &["cua", "--memory-max", "512M", "--memory-swap-max", "0", "private", "start", "/tmp/s"][..],
        &["cua", "--backend", "kms", "private", "control", "/tmp/s", "info"][..],
    ] {
        let parsed = Args::try_parse_from(misplaced).unwrap();
        assert!(parsed.validate_private_outer_args().is_err(), "accepted {misplaced:?}");
    }

    // Deferred KMSCUA_PRIVATE env handling: empty env does not block parsing `cua private`,
    // empty env errors on default attach, and non-empty env selects SwayAttach or conflicts.
    assert_eq!(
        Args::try_parse_from(["cua", "doctor"])
            .unwrap()
            .resolve_selected_backend_with_env(Some(OsStr::new("/tmp/pdir")))
            .unwrap(),
        SelectedBackend::SwayAttach(PathBuf::from("/tmp/pdir"))
    );
    assert!(Args::try_parse_from(["cua", "doctor"])
        .unwrap()
        .resolve_selected_backend_with_env(Some(OsStr::new("")))
        .is_err());
    assert!(Args::try_parse_from(["cua", "--backend", "kms", "doctor"])
        .unwrap()
        .resolve_selected_backend_with_env(Some(OsStr::new("/tmp/pdir")))
        .is_err());
    assert_eq!(
        Args::try_parse_from(["cua", "--private", "/tmp/explicit", "doctor"])
            .unwrap()
            .resolve_selected_backend_with_env(Some(OsStr::new("/tmp/pdir")))
            .unwrap(),
        SelectedBackend::SwayAttach(PathBuf::from("/tmp/explicit"))
    );
}

#[test]
fn unified_backend_and_legacy_cli_aliases_resolve_and_validate() {
    // Unified `--backend` specs.
    assert_eq!(
        Args::try_parse_from(["cua", "--backend", "kms", "doctor"])
            .unwrap()
            .resolve_selected_backend()
            .unwrap(),
        SelectedBackend::Kms(PathBuf::from(kmscua::DEFAULT_SOCKET))
    );
    assert_eq!(
        Args::try_parse_from(["cua", "--backend", "kms:/tmp/custom.sock", "doctor"])
            .unwrap()
            .resolve_selected_backend()
            .unwrap(),
        SelectedBackend::Kms(PathBuf::from("/tmp/custom.sock"))
    );
    assert_eq!(
        Args::try_parse_from(["cua", "--backend", "virtual", "doctor"])
            .unwrap()
            .resolve_selected_backend()
            .unwrap(),
        SelectedBackend::Virtual(PathBuf::from(VIRTUAL_SOCKET))
    );
    assert_eq!(
        Args::try_parse_from(["cua", "--backend", "virtual:/tmp/v.sock", "status"])
            .unwrap()
            .resolve_selected_backend()
            .unwrap(),
        SelectedBackend::Virtual(PathBuf::from("/tmp/v.sock"))
    );
    assert_eq!(
        Args::try_parse_from(["cua", "--backend", "sway:/tmp/pdir", "doctor"])
            .unwrap()
            .resolve_selected_backend()
            .unwrap(),
        SelectedBackend::SwayAttach(PathBuf::from("/tmp/pdir"))
    );

    // `--backend sway:lazy` works with all lazy options identically to `--private-lazy`.
    let lazy_unified = Args::try_parse_from([
        "cua",
        "--backend",
        "sway:lazy",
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
    let SelectedBackend::SwayLazy(cfg_u) = lazy_unified.resolve_selected_backend().unwrap() else {
        panic!("expected SwayLazy");
    };
    let lazy_legacy = Args::try_parse_from([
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
    let SelectedBackend::SwayLazy(cfg_l) = lazy_legacy.resolve_selected_backend().unwrap() else {
        panic!("expected SwayLazy");
    };
    assert_eq!(cfg_u, cfg_l);
    assert_eq!(cfg_u.size, "960x720");
    assert!(cfg_u.xwayland && cfg_u.tablet);

    // Static idle traits on LazyPrivateBackend require zero IPC and report sway:lazy.
    let lazy_pen = LazyPrivateBackend::new(cfg_u);
    assert_eq!(lazy_pen.backend_info(), kmscua_desktop::BackendInfo::SWAY_LAZY);
    assert_eq!(SessionPolicy::resolve(&lazy_pen), SessionPolicy::backend_owned());
    assert!(lazy_pen.supports_pen() && !lazy_pen.supports_holds() && lazy_pen.types_unicode());

    // `x11` feature-gated resolution.
    let x11_env = Args::try_parse_from(["cua", "--backend", "x11", "mcp"]).unwrap();
    let x11_disp = Args::try_parse_from(["cua", "--backend", "x11::99", "mcp"]).unwrap();
    #[cfg(feature = "x11")]
    {
        assert_eq!(x11_env.resolve_selected_backend().unwrap(), SelectedBackend::X11("env".into()));
        assert_eq!(x11_disp.resolve_selected_backend().unwrap(), SelectedBackend::X11(":99".into()));
        assert!(Args::try_parse_from(["cua", "--backend", "kms", "--x11", ":99", "mcp"]).is_err());
        assert!(Args::try_parse_from(["cua", "--private-lazy", "--x11", ":99", "mcp"]).is_err());
    }
    #[cfg(not(feature = "x11"))]
    {
        assert!(x11_env
            .resolve_selected_backend()
            .unwrap_err()
            .to_string()
            .contains("without the x11 feature"));
        assert!(x11_disp
            .resolve_selected_backend()
            .unwrap_err()
            .to_string()
            .contains("without the x11 feature"));
    }

    // `cua backends` table lists all 4 backends without exposing doc-only tiers.
    let table = format_backends_table();
    for needle in [
        "BACKEND",
        "SPEC",
        "MODE",
        "DESCRIPTION",
        "kms",
        "sway",
        "virtual",
        "x11",
        "sway:lazy",
        VIRTUAL_SOCKET,
    ] {
        assert!(table.contains(needle), "missing {needle} in backends table:\n{table}");
    }
    assert!(
        !table.contains("Tier") && !table.contains("TIER"),
        "unexpected tier in backends table:\n{table}"
    );
    assert!(Args::try_parse_from(["cua", "backends"]).is_ok());

    // Conflicts between `--backend` and legacy selector flags are rejected by Clap.
    for conflict in [
        &["cua", "--backend", "kms", "--socket", "/tmp/a.sock", "doctor"][..],
        &["cua", "--backend", "kms", "--private", "/tmp/pdir", "doctor"][..],
        &["cua", "--backend", "kms", "--private-lazy", "mcp"][..],
        &["cua", "--private-lazy", "--socket", "/tmp/a.sock", "mcp"][..],
        &["cua", "--private-lazy", "--private", "/tmp/pdir", "mcp"][..],
        &["cua", "--private-lazy", "--memory-swap-max", "0", "mcp"][..],
    ] {
        assert!(Args::try_parse_from(conflict).is_err(), "accepted {conflict:?}");
    }

    // Invalid specs, non-mcp lazy subcommands, and lazy opts on non-lazy backends fail cleanly.
    for bad_runtime in [
        &["cua", "--backend", "bogus", "doctor"][..],
        &["cua", "--backend", "kms:", "doctor"][..],
        &["cua", "--backend", "virtual:", "doctor"][..],
        &["cua", "--backend", "sway", "doctor"][..],
        &["cua", "--backend", "sway:", "doctor"][..],
        &["cua", "--backend", "x11:", "doctor"][..],
        &["cua", "--backend", "sway:lazy", "doctor"][..],
        &["cua", "--private-lazy", "doctor"][..],
        &["cua", "--size", "800x600", "mcp"][..],
        &["cua", "--backend", "kms", "--xwayland", "mcp"][..],
        &["cua", "--backend", "sway:/tmp/d", "--tablet", "mcp"][..],
        &["cua", "--backend", "sway:lazy", "--size", "100x100", "mcp"][..],
        &["cua", "--backend", "sway:lazy", "--memory-max", "2048G", "mcp"][..],
        &["cua", "mcp", "--max-side", "0"][..],
    ] {
        let parsed = Args::try_parse_from(bad_runtime).unwrap();
        assert!(parsed.resolve_selected_backend().is_err(), "accepted {bad_runtime:?}");
    }
}

#[test]
fn explicit_kms_and_virtual_selectors_preserve_declared_backend_through_open_backend() {
    use kmscua_desktop::BackendInfo;

    let cases = [
        (&["cua", "--backend", "kms:/run/kmscua-virtual/cuad/cuad.sock", "doctor"][..], BackendInfo::KMS),
        (&["cua", "--backend", "virtual:/run/kmscua/cuad.sock", "doctor"][..], BackendInfo::VIRTUAL),
        (&["cua", "--backend", "kms", "doctor"][..], BackendInfo::KMS),
        (&["cua", "--backend", "virtual", "doctor"][..], BackendInfo::VIRTUAL),
        (&["cua", "--socket", "/run/kmscua-virtual/cuad/cuad.sock", "doctor"][..], BackendInfo::VIRTUAL),
        (&["cua", "--socket", "/run/kmscua/cuad.sock", "doctor"][..], BackendInfo::KMS),
    ];

    for (argv, expected) in cases {
        let selected = Args::try_parse_from(argv).unwrap().resolve_selected_backend().unwrap();
        let backend = open_backend(&selected).unwrap();
        assert_eq!(backend.backend_info(), expected, "argv={argv:?}");
    }
}
